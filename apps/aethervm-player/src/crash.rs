//! Tells the user when a machine or Android cannot go on, and when AetherVM itself crashes.
//!
//! A program cannot be trusted to tell of its own crash. So each machine and Android has a helper: a
//! second AetherVM without a window that waits for the end of the first one.

use crate::androids;
use crate::controls;
use crate::dialog::{self, Dialog, Kind};
use crate::machines;
use crate::manager;
use aethervm_core::{Trouble, TroubleSink};
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio, exit};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::{env, panic};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
};

/// What runs
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Guest {
    Machine,
    Android,
}

impl Guest {
    const NAMES: [(Self, &str); 2] = [(Self::Machine, "machine"), (Self::Android, "android")];

    fn log(self, folder: &Path) -> Option<PathBuf> {
        let name = if self == Self::Machine { machines::LOG_FILE } else { "logcat.txt" };
        Some(folder.join(name)).filter(|log| log.exists())
    }
}

/// What the helper hears before a wanted end
const END_IS_WANTED: &str = "The end is wanted.";

/// Where the helper hears what went wrong in the program itself
static HELPER: Mutex<Option<ChildStdin>> = Mutex::new(None);
/// The thread with a message that the user has not answered yet
static MESSAGE: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Ends the program because that is wanted.
///
/// It does not unload anything first, as `std::process::exit` would. Windows' graphics libraries fail
/// then if other threads are still drawing, and Windows writes a report of all the machine's memory,
/// which can take a minute.
pub fn leave() -> ! {
    leave_with(0)
}

/// Does the same with another exit code, such as 1 for an error that was told already.
pub fn leave_with(code: u32) -> ! {
    aethervm_core::disk::save_all();
    if let Ok(mut helper) = HELPER.try_lock()
        && let Some(helper) = helper.as_mut()
    {
        let _ = writeln!(helper, "{END_IS_WANTED}");
    }
    let _ = io::stdout().flush();
    unsafe {
        let _ = TerminateProcess(GetCurrentProcess(), code);
    }
    exit(0) // Never reached
}

/// Starts the helper for this program.
pub fn start_helper(guest: Guest, folder: &Path) {
    let name = Guest::NAMES.iter().find(|known| known.0 == guest).map_or("", |known| known.1);
    let helper = env::current_exe().and_then(|program| {
        Command::new(program)
            .args(["--helper", &std::process::id().to_string(), name])
            .arg(folder)
            .creation_flags(manager::CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    });
    match helper {
        Ok(helper) => *HELPER.lock().unwrap() = helper.stdin,
        Err(e) => return eprintln!("[AetherVM] Nobody will tell of a crash: {e}"),
    }
    let usual = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        usual(info);
        // Another thread may be in here, too.
        if let Ok(mut helper) = HELPER.try_lock()
            && let Some(helper) = helper.as_mut()
        {
            let _ = writeln!(helper, "{}", info.to_string().replace('\n', " "));
        }
    }));
}

/// Waits for the end of the program `process`, and tells the user if that was a crash.
pub fn help(process: &str, guest: &str, folder: &Path) -> Option<()> {
    let guest = Guest::NAMES.iter().find(|known| known.1 == guest)?.0;
    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    let process = unsafe { OpenProcess(access, false, process.parse().ok()?).ok()? };
    // Ends with the program
    let mut said = Vec::new();
    let _ = io::stdin().read_to_end(&mut said);
    let mut code = 0;
    unsafe {
        WaitForSingleObject(process, INFINITE);
        let _ = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
    }
    let said = String::from_utf8_lossy(&said);
    let first = said.lines().next().filter(|first| !first.is_empty());
    if first == Some(END_IS_WANTED) {
        return None;
    }
    let text = explain_crash(guest, code, first)?;
    let dialog = Dialog {
        kind: Kind::Error,
        title: format!("{} was stopped by a crash", androids::title(folder)),
        text,
        buttons: vec!["Start again", "Close"],
        usual: 1,
        log: guest.log(folder),
    };
    if dialog::show(HWND::default(), dialog) == Some(0) {
        let started = match guest {
            Guest::Machine => machines::start(folder),
            Guest::Android => manager::start_program(&["--open".as_ref(), folder.as_os_str()]),
        };
        if let Err(e) = started {
            dialog::show_error(HWND::default(), &format!("It cannot start again.\n\n{e}"));
        }
    }
    Some(())
}

/// Describes the end of the program with this code, or returns nothing if it was no crash.
fn explain_crash(guest: Guest, code: u32, said: Option<&str>) -> Option<String> {
    const PANIC: u32 = 101;
    const ABORT: u32 = 3;
    const GRAPHICS: u32 = 0x87A;
    /// Ctrl+C, or the end of the Windows session
    const INTERRUPTED: u32 = 0xC000_013A;
    let reason = match code {
        PANIC | ABORT => "it met an error that it could not handle",
        INTERRUPTED => return None,
        GRAPHICS => "Windows' graphics library failed, perhaps because the graphics card was reset",
        0xC000_0005 => "it used memory that is not its own",
        0xC000_0409 => "it ended itself after an error",
        0xC000_00FD => "it ran out of stack",
        0xC000_0017 | 0xC000_012D => "Windows ran out of memory",
        0xC000_0000..=0xCFFF_FFFF => "Windows ended it",
        // Its usual end, or somebody ended it with the Task Manager (1) or PowerShell (-1).
        _ => return None,
    };
    let detail = match (said, guest) {
        (Some(said), _) => said.to_string(),
        (None, Guest::Machine) => {
            "If this happens again, try it without 3D acceleration (Settings, Display).".into()
        }
        (None, Guest::Android) => {
            "If this happens again, try it with the graphics card turned off (Settings, \
             Performance)."
                .into()
        }
    };
    Some(format!(
        "AetherVM itself has crashed: {reason} (code {code:#X}). What was not saved is lost.\n\n\
         {detail}"
    ))
}

/// Returns what tells the user of trouble, in front of `window`.
pub fn teller(guest: Guest, folder: &Path, window: isize) -> TroubleSink {
    let folder = folder.to_path_buf();
    Box::new(move |trouble| {
        let folder = folder.clone();
        // The machine keeps running meanwhile.
        let thread = thread::spawn(move || {
            let (title, text) = explain(&androids::title(&folder), guest, &trouble);
            let dialog = Dialog {
                kind: Kind::Error,
                title,
                text,
                buttons: vec!["Restart", "Switch off", "Keep open"],
                // The user may just be typing something else.
                usual: 2,
                log: guest.log(&folder),
            };
            match dialog::show(HWND(window as *mut _), dialog) {
                Some(answer @ 0..=1) => {
                    if answer == 0 {
                        controls::start_again();
                    }
                    leave()
                }
                _ => {}
            }
        });
        *MESSAGE.lock().unwrap() = Some(thread);
    })
}

/// Waits until the user has answered what `teller` told, if anything.
pub fn wait_for_answer() {
    let thread = MESSAGE.lock().unwrap().take();
    thread.into_iter().for_each(|thread| drop(thread.join()));
}

/// Tells that the machine has stopped because of `failure`, and ends the program.
pub fn end(guest: Guest, folder: &Path, window: isize, failure: Option<String>) -> ! {
    let reason = failure.unwrap_or("It stopped for an unknown reason.".into());
    let dialog = Dialog {
        kind: Kind::Error,
        title: format!("{} has crashed", androids::title(folder)),
        text: format!("{reason}\n\nWhat was not saved in it is lost."),
        buttons: vec!["Restart", "Close"],
        usual: 1,
        log: guest.log(folder),
    };
    if dialog::show(HWND(window as *mut _), dialog) == Some(0) {
        controls::start_again();
    }
    leave()
}

/// Title and text
fn explain(name: &str, guest: Guest, trouble: &Trouble) -> (String, String) {
    match trouble {
        Trouble::Asleep(Some(words)) | Trouble::InCircles(Some(words)) => {
            let hint = if words.contains("out of I/O address space") || words.contains("out of 32bit") {
                "It has no room for all devices of the machine. That is a fault of AetherVM, not of \
                 the system you want to start. Another network card or graphics card in the settings \
                 may help."
            } else {
                "Other choices in the settings, under System, may help."
            };
            (
                format!("{name} cannot start"),
                format!("The BIOS gave up before any system started. {hint}\n\nIts last message: {words}"),
            )
        }
        Trouble::Asleep(None) => (
            format!("{name} has stopped"),
            "The system in it has put its processor to sleep for good, so it does not react anymore. \
             If you have just shut it down, you can switch it off now. Otherwise it has crashed."
                .into(),
        ),
        Trouble::InCircles(None) => (
            format!("{name} seems to be stuck"),
            "For half a minute its processor has only repeated the same few instructions, and it \
             does not react to anything. Most likely the system in it has crashed."
                .into(),
        ),
        Trouble::KernelPanic(reason) => {
            let system = if guest == Guest::Android { "Android" } else { "Linux" };
            (
                format!("{name} has crashed"),
                format!("{system} met an error that it could not handle: {reason}"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_crashes_are_told() {
        for code in [0, 1, 0xC000_013A, 0x4001_0004, u32::MAX] {
            assert_eq!(explain_crash(Guest::Machine, code, Some("x")), None);
        }
        let text = explain_crash(Guest::Android, 0xC000_0005, None).unwrap();
        assert!(text.contains("0xC0000005") && text.contains("Performance"));
        let text = explain_crash(Guest::Machine, 101, Some("panicked at cpu.rs")).unwrap();
        assert!(text.ends_with("panicked at cpu.rs"));
    }

    #[test]
    fn a_bios_that_gives_up_is_quoted() {
        let words = "PCI: out of I/O address space";
        let (title, text) =
            explain("Vista", Guest::Machine, &Trouble::Asleep(Some(words.into())));
        assert_eq!(title, "Vista cannot start");
        assert!(text.contains("Another network card") && text.ends_with(words));
    }
}
