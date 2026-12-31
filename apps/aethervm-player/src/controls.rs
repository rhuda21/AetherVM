//! Carries out what the toolbar and the window ask of Android, over the debugging connection.

use crate::adb::{self, Adb};
use crate::crash;
use crate::screenshot;
use crate::settings::Settings;
use crate::sharing;
use crate::window::Notices;
use aethervm_core::GuestNetwork;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, io, thread};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

/// How long Android may take to shut down.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to tell that something was done.
const NOTICE_TIME: Duration = Duration::from_secs(4);

pub enum Action {
    /// Holds the screen upright or sideways.
    Turn { sideways: bool },
    Screenshot,
    /// Sets Android's clock, which stood still during a pause.
    SetClock,
    /// Copies Android's Downloads to Windows.
    Fetch,
    /// Shuts Android down and ends the program, or starts it again.
    Close { restart: bool },
}

static RESTART: AtomicBool = AtomicBool::new(false);

static FETCHING: AtomicBool = AtomicBool::new(false);

/// Carries out all `actions` one after the other on a new thread. `settings` is the file with the
/// settings, and `sent` the list of files that came from Windows.
pub fn start(
    actions: Receiver<Action>,
    network: Arc<GuestNetwork>,
    notices: Notices,
    settings: PathBuf,
    sent: PathBuf,
) {
    thread::spawn(move || {
        for action in actions {
            let connect = || network.connect(adb::PORT).and_then(Adb::connect);
            let result = match action {
                Action::Turn { sideways } => connect().and_then(|adb| turn(adb, sideways)),
                Action::Screenshot => connect().map(|adb| {
                    let folder = Settings::load(&settings).screenshots_folder();
                    notices.set_status(&match take_screenshot(adb, &folder) {
                        Ok(name) => format!("Saved {name} in {}", folder.display()),
                        Err(e) => format!("Cannot save a screenshot in {}: {e}", folder.display()),
                    });
                    thread::sleep(NOTICE_TIME);
                    notices.set_status("");
                }),
                Action::SetClock => connect().and_then(|mut adb| {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
                    run(&mut adb, &format!("su 0 date @{}", now.as_secs())).map(drop)
                }),
                Action::Fetch => connect().map(|adb| {
                    // Nothing else has to wait for this.
                    if !FETCHING.swap(true, Ordering::AcqRel) {
                        let folder = Settings::load(&settings).files_folder();
                        let (sent, notices) = (sent.clone(), notices.clone());
                        thread::spawn(move || {
                            fetch(adb, &folder, &sent, &notices);
                            FETCHING.store(false, Ordering::Release);
                        });
                    }
                }),
                Action::Close { restart } => {
                    RESTART.store(restart, Ordering::Relaxed);
                    thread::spawn(|| {
                        thread::sleep(CLOSE_TIMEOUT);
                        leave();
                    });
                    // This ends the VM, and `leave` is called for that.
                    match connect() {
                        // The connection may well break before the command has ended.
                        Ok(mut adb) => drop(run(&mut adb, "reboot")),
                        Err(_) => leave(), // Android has not started, or no longer works.
                    }
                    Ok(())
                }
            };
            if let Err(e) = result {
                eprintln!("[AetherVM] Cannot reach Android: {e}");
                notices.set_status("Android is not ready yet");
                thread::sleep(NOTICE_TIME);
                notices.set_status("");
            }
        }
    });
}

/// Copies Android's Downloads and shows them.
fn fetch(mut adb: Adb<TcpStream>, folder: &Path, sent: &Path, notices: &Notices) {
    notices.set_status("Looking for new files in Android's Downloads");
    match sharing::fetch(&mut adb, folder, sent, notices) {
        Ok(count) => {
            notices.set_status(&match count {
                0 => "There is nothing new in Android's Downloads".into(),
                1 => "Copied 1 file from Android".into(),
                _ => format!("Copied {count} files from Android"),
            });
            let name = HSTRING::from(folder);
            unsafe { ShellExecuteW(None, w!("open"), &name, None, None, SW_SHOWNORMAL) };
            thread::sleep(NOTICE_TIME);
            notices.set_status("");
        }
        Err(reason) => {
            eprintln!("[AetherVM] Cannot copy files from Android: {reason}");
            notices.set_status("");
            notices.show_error(&format!("Cannot copy files from Android.\n\n{reason}"));
        }
    }
}

/// Ends the program, and starts it again if that was asked for.
pub fn leave() -> ! {
    if RESTART.load(Ordering::Relaxed) {
        start_again();
    }
    crash::leave()
}

/// Starts another program like this one.
pub fn start_again() {
    let started = env::current_exe()
        .and_then(|program| Command::new(program).args(env::args_os().skip(1)).spawn());
    if let Err(e) = started {
        eprintln!("[AetherVM] Cannot start again: {e}");
    }
}

fn run(adb: &mut Adb<TcpStream>, command: &str) -> io::Result<Vec<u8>> {
    adb.run_raw(command, io::empty(), 0, |_| ())
}

fn turn(mut adb: Adb<TcpStream>, sideways: bool) -> io::Result<()> {
    // Sideways, every app has to follow. Upright, apps made for sideways may still turn.
    let command = if sideways {
        "cmd window user-rotation lock 1; cmd window fixed-to-user-rotation enabled"
    } else {
        "cmd window user-rotation lock 0; cmd window fixed-to-user-rotation default"
    };
    run(&mut adb, command).map(drop)
}

/// Saves a picture of Android's screen and returns its name.
fn take_screenshot(mut adb: Adb<TcpStream>, folder: &Path) -> io::Result<String> {
    let picture = run(&mut adb, "screencap -p")?;
    if !picture.starts_with(b"\x89PNG") {
        return Err(io::Error::other(String::from_utf8_lossy(&picture).into_owned()));
    }
    let file = screenshot::new_file(folder)?;
    fs::write(&file, picture)?;
    Ok(file.file_name().unwrap_or_default().to_string_lossy().into())
}
