//! Installs APK files in Android.

use crate::adb::{self, Adb};
use crate::apk;
use crate::window::Notices;
use aethervm_core::GuestNetwork;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// How long Android may take to boot.
const BOOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How long to tell that an app was installed.
const NOTICE_TIME: Duration = Duration::from_secs(6);

/// Installs all `files` one after the other on a new thread. `runs_arm` tells whether Android can
/// run apps made for ARM processors.
pub fn start(files: Receiver<PathBuf>, network: GuestNetwork, notices: Notices, runs_arm: bool) {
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
            match install(&file, &name, &network, &notices, runs_arm) {
                Ok(()) => {
                    println!("[AetherVM] Installed {name}");
                    notices.set_status(&format!("Installed {name}"));
                }
                Err(reason) => {
                    eprintln!("[AetherVM] Cannot install {name}: {reason}");
                    notices.set_status("");
                    notices.show_error(&format!("Cannot install {name}.\n\n{reason}"));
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
    if path.is_dir() {
        return Err("This is a folder, not an APK file.".into());
    }
    let unreadable = |e: io::Error| format!("The file cannot be read: {e}");
    let mut file = File::open(path).map_err(unreadable)?;
    let size = file.metadata().map_err(unreadable)?.len();
    if let Some(obstacle) = apk::find_obstacle(&mut file, runs_arm).map_err(unreadable)? {
        return Err(obstacle.into());
    }
    io::Seek::rewind(&mut file).map_err(unreadable)?;

    let mut adb = connect(network, notices)?;
    let mut shown = None;
    let show = |sent: u64| {
        let percent = sent * 100 / size;
        if shown != Some(percent) {
            shown = Some(percent);
            notices.set_status(&if sent < size {
                format!("Installing {name}: {percent}%")
            } else {
                format!("Installing {name}: finishing")
            });
        }
    };
    // Test versions of apps are welcome too (-t).
    let output = adb
        .run(&format!("cmd package install -t -S {size}"), file, size, show)
        .map_err(|e| format!("The connection to Android broke off: {e}"))?;
    if output.trim_start().starts_with("Success") { Ok(()) } else { Err(explain(&output)) }
}

/// Connects to Android, once it is ready to install apps.
fn connect(network: &GuestNetwork, notices: &Notices) -> Result<Adb<std::net::TcpStream>, String> {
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
    const REASONS: [(&str, &str); 9] = [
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
        ("INSTALL_PARSE_FAILED_NO_CERTIFICATES", "The app is not signed, or its file is damaged."),
    ];
    let output = output.trim();
    match REASONS.iter().find(|(code, _)| output.contains(code)) {
        Some((_, reason)) => reason.to_string(),
        None if output.is_empty() => "Android gave no reason.".into(),
        None => format!("Android said: {output}"),
    }
}
