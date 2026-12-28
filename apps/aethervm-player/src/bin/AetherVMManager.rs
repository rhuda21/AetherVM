//! Shows the virtual machines for other systems than Android, without a console window. This is the
//! program to double-click.

#![windows_subsystem = "windows"]
#![allow(non_snake_case)] // The file carries the product's name.

#[path = "../launcher.rs"]
mod launcher;

fn main() {
    launcher::start_player(["--machines".into()]);
}
