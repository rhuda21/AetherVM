//! Lets the user pick apps, files and folders.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

/// Room for the names of many files.
const BUFFER_SIZE: usize = 32 << 10;

/// Waits until the user has picked files, or none.
pub fn pick_files(owner: HWND) -> Vec<PathBuf> {
    let filter = w!("Android apps\0*.apk;*.xapk;*.apks;*.apkm\0All files\0*.*\0");
    pick(owner, w!("Install apps or send files"), filter, OFN_ALLOWMULTISELECT)
}

/// Waits until the user has picked the image of a CD or DVD, or none.
pub fn pick_disc(owner: HWND) -> Option<PathBuf> {
    let filter = w!("Disc images\0*.iso\0All files\0*.*\0");
    pick(owner, w!("Choose a disc image"), filter, Default::default()).pop()
}

fn pick(
    owner: HWND,
    title: PCWSTR,
    filter: PCWSTR,
    flags: OPEN_FILENAME_FLAGS,
) -> Vec<PathBuf> {
    let mut buffer = vec![0u16; BUFFER_SIZE];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: filter,
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: BUFFER_SIZE as u32,
        lpstrTitle: title,
        Flags: flags
            | OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_HIDEREADONLY
            | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut dialog) }.as_bool() { split(&buffer) } else { Vec::new() }
}

/// Waits until the user has picked a folder, or none. `current` is where to start.
pub fn pick_folder(owner: HWND, current: &Path) -> Option<PathBuf> {
    unsafe {
        // The dialog needs this. Doing it again does no harm.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR).ok()?;
        let start: windows::core::Result<IShellItem> =
            SHCreateItemFromParsingName(&HSTRING::from(current), None);
        if let Ok(start) = start {
            let _ = dialog.SetFolder(&start);
        }
        dialog.Show(owner).ok()?;
        let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let folder = OsString::from_wide(name.as_wide());
        CoTaskMemFree(Some(name.0.cast()));
        Some(folder.into())
    }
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
