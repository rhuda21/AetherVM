//! Installs APK files, and bundles of them, in Android. Other files are copied there.

use crate::adb::{self, Adb};
use crate::apk::{self, Package};
use crate::sharing;
use crate::window::Notices;
use crate::zip::{self, Entry};
use aethervm_core::GuestNetwork;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// How long Android may take to boot.
const BOOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How long to tell that an app was installed.
const NOTICE_TIME: Duration = Duration::from_secs(6);

/// Files with these extensions are installed instead of copied.
const APPS: [&str; 4] = ["apk", "xapk", "apks", "apkm"];

/// Installs or copies all `files` one after the other on a new thread. `sent` is the list of copied
/// files. `runs_arm` tells whether Android can run apps made for ARM processors.
pub fn start(
    files: Receiver<PathBuf>,
    network: Arc<GuestNetwork>,
    notices: Notices,
    sent: PathBuf,
    runs_arm: bool,
) {
    thread::spawn(move || {
        loop {
            let file = match files.recv_timeout(NOTICE_TIME) {
                Ok(file) => file,
                Err(RecvTimeoutError::Timeout) => {
                    notices.set_status("");
                    match files.recv() {
                        Ok(file) => file,
                        Err(_) => return,
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let extension = file.extension().unwrap_or_default();
            let is_app =
                !file.is_dir() && APPS.iter().any(|app| extension.eq_ignore_ascii_case(app));
            let (result, done, verb) = if is_app {
                let result = install(&file, &name, &network, &notices, runs_arm);
                (result, format!("Installed {name}"), "install")
            } else {
                let result = connect(&network, &notices)
                    .and_then(|mut adb| sharing::send(&file, &mut adb, &sent, &notices));
                (result, format!("Copied {name} to Android's Downloads"), "copy")
            };
            match result {
                Ok(()) => {
                    println!("[AetherVM] {done}");
                    notices.set_status(&done);
                }
                Err(reason) => {
                    eprintln!("[AetherVM] Cannot {verb} {name}: {reason}");
                    notices.set_status("");
                    notices.show_error(&format!("Cannot {verb} {name}.\n\n{reason}"));
                }
            }
        }
    });
}

fn install(
    path: &Path,
    name: &str,
    network: &GuestNetwork,
    notices: &Notices,
    runs_arm: bool,
) -> Result<(), String> {
    let unreadable = |e: io::Error| format!("The file cannot be read: {e}");
    let mut file = File::open(path).map_err(unreadable)?;
    let size = file.metadata().map_err(unreadable)?.len();
    let package = apk::examine(&file, runs_arm).map_err(unreadable)??;
    let total = match &package {
        Package::Single => size,
        Package::Bundle { apks, data } => {
            apks.iter().chain(data.iter().map(|file| &file.entry)).map(|entry| entry.size).sum()
        }
    };

    let mut android = Android {
        adb: connect(network, notices)?,
        name,
        notices,
        total,
        done: 0,
        shown: None,
    };
    match package {
        Package::Single => {
            file.rewind().map_err(unreadable)?;
            // Test versions of apps are welcome too (-t).
            android.send(&format!("cmd package install -t -S {size}"), &file, size)?;
        }
        Package::Bundle { apks, data } => {
            android.install_together(&file, &apks)?;
            for part in data {
                let folder = format!("/sdcard/Android/obb/{}", part.app);
                let size = part.entry.size;
                let path = format!("{folder}/{}", part.name);
                // The file would belong to the debugging service, and be closed to the app.
                let command = format!(
                    "mkdir -p {folder} && head -c {size} > {path} && echo Success; \
                     chmod 777 {folder}; chmod 666 {path}"
                );
                android.send_entry(&command, &file, &part.entry).map_err(|reason| {
                    format!("The app is installed, but its data file {} is not. {reason}", part.name)
                })?;
            }
        }
    }
    Ok(())
}

/// Sends the parts of one app to Android, and shows how far that is.
struct Android<'a> {
    adb: Adb<TcpStream>,
    name: &'a str,
    notices: &'a Notices,
    /// The size of all parts together.
    total: u64,
    done: u64,
    shown: Option<u64>,
}

impl Android<'_> {
    /// Installs all APKs of a bundle in one go, since none of them works alone.
    fn install_together(&mut self, bundle: &File, apks: &[Entry]) -> Result<(), String> {
        let size: u64 = apks.iter().map(|apk| apk.size).sum();
        let created = self.ask(&format!("cmd package install-create -t -S {size}"))?;
        let session: u32 = created
            .split_once('[')
            .and_then(|(_, rest)| rest.split_once(']')?.0.parse().ok())
            .ok_or_else(|| explain(&created))?;
        let result = apks.iter().enumerate().try_for_each(|(i, apk)| {
            let size = apk.size;
            let command = format!("cmd package install-write -S {size} {session} part{i}.apk -");
            self.send_entry(&command, bundle, apk)
        });
        let result = result.and_then(|()| self.ask_to(&format!("install-commit {session}")));
        if result.is_err() {
            // Otherwise Android would keep the parts for days.
            let _ = self.ask(&format!("cmd package install-abandon {session}"));
        }
        result
    }

    fn ask(&mut self, command: &str) -> Result<String, String> {
        self.adb.run(command, io::empty(), 0, |_| ()).map_err(broken_off)
    }

    fn ask_to(&mut self, command: &str) -> Result<(), String> {
        check(&self.ask(&format!("cmd package {command}"))?)
    }

    fn send_entry(&mut self, command: &str, bundle: &File, entry: &Entry) -> Result<(), String> {
        let input = zip::open(bundle, entry)
            .map_err(|e| format!("{} cannot be unpacked: {e}.", entry.name))?;
        self.send(command, input, entry.size)
    }

    /// Runs a command that takes `size` bytes of `input` and reports success.
    fn send(&mut self, command: &str, input: impl Read, size: u64) -> Result<(), String> {
        let mut input = Input { inner: input, error: None };
        let Self { adb, name, notices, total, done, shown } = self;
        let output = adb.run(command, &mut input, size, |sent| {
            let sent = *done + sent;
            let percent = sent * 100 / *total;
            if *shown != Some(percent) {
                *shown = Some(percent);
                notices.set_status(&if sent < *total {
                    format!("Installing {name}: {percent}%")
                } else {
                    format!("Installing {name}: finishing")
                });
            }
        });
        *done += size;
        if let Some(e) = input.error {
            return Err(format!("The file cannot be read: {e}"));
        }
        check(&output.map_err(broken_off)?)
    }
}

/// Remembers whether reading failed, to tell that apart from a lost connection.
struct Input<R> {
    inner: R,
    error: Option<String>,
}

impl<R: Read> Read for Input<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buffer);
        match &result {
            Err(e) => self.error = Some(e.to_string()),
            // Only as much is read as there should be.
            Ok(0) if !buffer.is_empty() => self.error = Some("it ends too early".into()),
            Ok(_) => {}
        }
        result
    }
}

fn broken_off(e: io::Error) -> String {
    format!("The connection to Android broke off: {e}")
}

fn check(output: &str) -> Result<(), String> {
    if output.trim_start().starts_with("Success") { Ok(()) } else { Err(explain(output)) }
}

/// Connects to Android, once it is ready to install apps.
fn connect(network: &GuestNetwork, notices: &Notices) -> Result<Adb<TcpStream>, String> {
    let start = Instant::now();
    loop {
        let ready = network.connect(adb::PORT).and_then(Adb::connect).and_then(|mut adb| {
            let booted = adb.run("getprop sys.boot_completed", io::empty(), 0, |_| ())?;
            Ok((booted.trim() == "1").then_some(adb))
        });
        if let Ok(Some(adb)) = ready {
            return Ok(adb);
        }
        if start.elapsed() > BOOT_TIMEOUT {
            return Err(match ready {
                Err(e) => format!("Android does not answer: {e}"),
                Ok(_) => "Android has not finished starting.".into(),
            });
        }
        notices.set_status("Waiting for Android to start");
        thread::sleep(RETRY_INTERVAL);
    }
}

/// Puts Android's reason into plain words.
fn explain(output: &str) -> String {
    const REASONS: [(&str, &str); 11] = [
        (
            "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
            "A version from a different developer is already installed. Uninstall it first.",
        ),
        (
            "INSTALL_FAILED_VERSION_DOWNGRADE",
            "A newer version is already installed. Uninstall it first.",
        ),
        ("INSTALL_FAILED_INSUFFICIENT_STORAGE", "Android has too little free storage."),
        ("not enough space", "Android has too little free storage."),
        ("INSTALL_FAILED_OLDER_SDK", "The app needs a newer Android version."),
        ("INSTALL_FAILED_DEPRECATED_SDK_VERSION", "The app is too old for this Android version."),
        ("INSTALL_FAILED_NO_MATCHING_ABIS", "The app is made for a different kind of processor."),
        (
            "INSTALL_FAILED_MISSING_SPLIT",
            "The app consists of several APK files, and this is only one of them.",
        ),
        ("INSTALL_FAILED_INVALID_APK", "The parts of this app do not fit together."),
        ("No space left", "Android has too little free storage."),
        ("INSTALL_PARSE_FAILED_NO_CERTIFICATES", "The app is not signed, or its file is damaged."),
    ];
    let output = output.trim();
    match REASONS.iter().find(|(code, _)| output.contains(code)) {
        Some((_, reason)) => reason.to_string(),
        None if output.is_empty() => "Android gave no reason.".into(),
        None => format!("Android said: {output}"),
    }
}
