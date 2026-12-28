//! What the programs to double-click have in common: they start the player without a console window.

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn start_player(arguments: impl IntoIterator<Item = OsString>) {
    // It shows its own errors, but cannot do so if it is missing.
    let player = std::env::current_exe().unwrap().with_file_name("aethervm-player.exe");
    Command::new(&player)
        .args(arguments)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {}: {e}", player.display()));
}
