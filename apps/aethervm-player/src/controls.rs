//! Carries out what the toolbar and the window ask of Android, over the debugging connection.

use crate::adb::{self, Adb};
use crate::window::Notices;
use aethervm_core::GuestNetwork;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::Duration;
use std::{env, fs, io, thread};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

/// How long Android may take to shut down.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to tell that something was done.
const NOTICE_TIME: Duration = Duration::from_secs(4);

pub enum Action {
    /// Holds the screen upright or sideways.
    Turn { sideways: bool },
    Screenshot,
    /// Shuts Android down and ends the program, or starts it again.
    Close { restart: bool },
}

static RESTART: AtomicBool = AtomicBool::new(false);

/// Carries out all `actions` one after the other on a new thread.
pub fn start(actions: Receiver<Action>, network: Arc<GuestNetwork>, notices: Notices) {
    thread::spawn(move || {
        for action in actions {
            let connect = || network.connect(adb::PORT).and_then(Adb::connect);
            let result = match action {
                Action::Turn { sideways } => connect().and_then(|adb| turn(adb, sideways)),
                Action::Screenshot => connect().and_then(take_screenshot).map(|name| {
                    notices.set_status(&format!("Saved {name} in Pictures\\AetherVM"));
                    thread::sleep(NOTICE_TIME);
                    notices.set_status("");
                }),
                Action::Close { restart } => {
                    RESTART.store(restart, Ordering::Relaxed);
                    thread::spawn(|| {
                        thread::sleep(CLOSE_TIMEOUT);
                        leave();
                    });
                    // This ends the VM, and `leave` is called for that. Android's own power-off
                    // would leave the VM running, as there is no power button to press.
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

/// Ends the program, and starts it again if that was asked for.
pub fn leave() -> ! {
    if RESTART.load(Ordering::Relaxed) {
        let started = env::current_exe()
            .and_then(|program| Command::new(program).args(env::args_os().skip(1)).spawn());
        if let Err(e) = started {
            eprintln!("[AetherVM] Cannot start again: {e}");
        }
    }
    std::process::exit(0)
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
fn take_screenshot(mut adb: Adb<TcpStream>) -> io::Result<String> {
    let picture = run(&mut adb, "screencap -p")?;
    if !picture.starts_with(b"\x89PNG") {
        return Err(io::Error::other(String::from_utf8_lossy(&picture).into_owned()));
    }
    let folder = pictures_folder()?.join("AetherVM");
    fs::create_dir_all(&folder)?;
    let t = unsafe { GetLocalTime() };
    let name = format!(
        "Screenshot {}-{:02}-{:02} {:02}.{:02}.{:02}.{:03}.png",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    fs::write(folder.join(&name), picture)?;
    Ok(name)
}

fn pictures_folder() -> io::Result<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None)?;
        let folder = path.to_string().map(PathBuf::from).map_err(io::Error::other);
        CoTaskMemFree(Some(path.0.cast()));
        folder
    }
}
