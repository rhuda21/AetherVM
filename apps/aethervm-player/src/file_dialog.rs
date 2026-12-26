//! Lets the user pick apps to install.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::core::{PWSTR, w};

/// Room for the names of many files.
const BUFFER_SIZE: usize = 32 << 10;

/// Waits until the user has picked files, or none.
pub fn pick_apps(owner: HWND) -> Vec<PathBuf> {
    let mut buffer = vec![0u16; BUFFER_SIZE];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: w!("Android apps\0*.apk;*.xapk;*.apks;*.apkm\0All files\0*.*\0"),
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: BUFFER_SIZE as u32,
        lpstrTitle: w!("Install apps"),
        Flags: OFN_ALLOWMULTISELECT
            | OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_HIDEREADONLY
            | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut dialog) }.as_bool() { split(&buffer) } else { Vec::new() }
}

/// Takes the list apart. It is either one path, or a folder followed by names in it.
fn split(buffer: &[u16]) -> Vec<PathBuf> {
    let mut parts = buffer
        .split(|&unit| unit == 0)
        .take_while(|part| !part.is_empty())
        .map(|part| PathBuf::from(OsString::from_wide(part)));
    let Some(first) = parts.next() else { return Vec::new() };
    let files: Vec<_> = parts.map(|name| first.join(name)).collect();
    if files.is_empty() { vec![first] } else { files }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_taken_apart() {
        let split = |text: &str| split(&text.encode_utf16().collect::<Vec<_>>());
        assert_eq!(split("C:\\a.apk\0\0\0"), [PathBuf::from("C:\\a.apk")]);
        assert_eq!(split("C:\\x\0a.apk\0b.apk\0\0"), ["C:\\x\\a.apk", "C:\\x\\b.apk"].map(PathBuf::from));
        assert!(split("\0\0").is_empty());
    }
}
