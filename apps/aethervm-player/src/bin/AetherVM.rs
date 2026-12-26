//! Starts Android without a console window. This is the program to double-click. A shortcut may add
//! --machines to show the virtual machines instead.

#![windows_subsystem = "windows"]
#![allow(non_snake_case)] // The file carries the product's name.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    // It shows its own errors, but cannot do so if it is missing.
    let player = std::env::current_exe().unwrap().with_file_name("aethervm-player.exe");
    Command::new(&player)
        .args(std::env::args_os().skip(1))
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {}: {e}", player.display()));
}
