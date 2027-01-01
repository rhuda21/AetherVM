//! Keeps AetherVM up to date from its releases on GitHub.
//!
//! Each release has the installer and a small text about it beside it, both made by
//! `installer/build.ps1`. A program of its own (`--update`) looks for a newer one, downloads it, asks,
//! and waits until nothing of AetherVM runs any more, as Windows locks running programs.

use crate::dialog::{self, Dialog, Kind};
use crate::manager::start_program;
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, thread};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Where the newest release's files are. Test builds can have their own place.
const PLACE: &str = match option_env!("AETHERVM_UPDATES") {
    Some(place) => place,
    None => "https://github.com/rhuda21/AetherVM/releases/latest/download/",
};
const WEBSITE: &str = "https://github.com/rhuda21/AetherVM/releases/latest";
const ABOUT: &str = "update.txt";
const LARGEST_ABOUT: usize = 64 << 10;
const LARGEST_INSTALLER: usize = 200 << 20;
/// How often to look without being asked, in seconds
const INTERVAL: u64 = 24 * 60 * 60;
const NOT_FOUND: u32 = 404;

/// What a release says about itself.
#[derive(Debug, PartialEq)]
struct Release {
    version: [u32; 3],
    sha256: String,
}

impl Release {
    fn parse(text: &str) -> Option<Self> {
        let value = |name: &str| {
            let mut lines = text.lines().filter_map(|line| line.split_once('='));
            lines.find(|(key, _)| key.trim() == name).map(|(_, value)| value.trim())
        };
        let sha256 = value("sha256")?.to_ascii_lowercase();
        let is_hash = sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit());
        Some(Self { version: parse_version(value("version")?)?, sha256: is_hash.then_some(sha256)? })
    }

    fn name(&self) -> String {
        self.version.map(|part| part.to_string()).join(".")
    }

    fn installer(&self) -> String {
        format!("AetherVM-{}-setup.exe", self.name())
    }
}

fn parse_version(text: &str) -> Option<[u32; 3]> {
    let parts: Option<Vec<u32>> = text.split('.').map(|part| part.parse().ok()).collect();
    parts?.try_into().ok()
}

/// What is remembered from one time to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Memory {
    is_automatic: bool,
    /// When it looked last, in seconds since 1970
    looked: u64,
}

impl Memory {
    fn parse(text: &str) -> Self {
        let mut memory = Self { is_automatic: true, looked: 0 };
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            match key.trim() {
                "automatic" => memory.is_automatic = value.trim() != "off",
                "looked" => memory.looked = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
        memory
    }

    fn load() -> Self {
        Self::parse(&fs::read_to_string(folder().join("memory.txt")).unwrap_or_default())
    }

    fn save(&self) -> io::Result<()> {
        let automatic = if self.is_automatic { "on" } else { "off" };
        fs::create_dir_all(folder())?;
        let text = format!("automatic = {automatic}\nlooked = {}\n", self.looked);
        fs::write(folder().join("memory.txt"), text)
    }

    /// A clock that was wrong once must not keep it from looking for years.
    fn is_due(&self, now: u64) -> bool {
        self.is_automatic && !(self.looked..self.looked.saturating_add(INTERVAL)).contains(&now)
    }
}

fn folder() -> PathBuf {
    let parent = env::var_os("LOCALAPPDATA").map_or_else(env::temp_dir, PathBuf::from);
    parent.join("AetherVM").join("updates")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Looks for an update if it is time for that. Does not hold up the caller.
pub fn look_sometimes() {
    if Memory::load().is_due(now()) {
        let _ = start_program(&["--update".as_ref(), "automatic".as_ref()]);
    }
}

/// Looks for an update because the user wants it, and tells the result.
pub fn look_now() -> io::Result<()> {
    start_program(&["--update".as_ref(), "asked".as_ref()])
}

/// The program that looks for an update. It only tells about problems if the user has asked.
pub fn run(is_asked: bool) {
    // Windows closes it at the end of the program.
    let first = unsafe { CreateMutexW(None, true, w!("AetherVM update")) };
    if first.is_err() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if is_asked {
            let text = "It may be waiting until AetherVM's windows and machines are closed.";
            dialog::show_info(HWND::default(), "An update is already under way", text);
        }
        return;
    }
    let release = find();
    if !matches!(release, Err(_)) {
        let _ = Memory { looked: now(), ..Memory::load() }.save();
    }
    let result = release.and_then(|release| match release {
        Some(release) if Some(release.version) > parse_version(VERSION) => offer(&release),
        _ if is_asked => Ok(tell_up_to_date()),
        _ => Ok(()),
    });
    if let Err(e) = result {
        eprintln!("[AetherVM] No update: {e}");
        if is_asked {
            dialog::show_error(HWND::default(), &format!("AetherVM cannot be updated now.\n\n{e}"));
        }
    }
}

/// The newest release, if there is one at all
fn find() -> Result<Option<Release>, Box<dyn Error>> {
    match download(&format!("{PLACE}{ABOUT}"), LARGEST_ABOUT)? {
        Some(text) => {
            let release = Release::parse(&String::from_utf8_lossy(&text));
            Ok(Some(release.ok_or("GitHub's answer about the newest version makes no sense.")?))
        }
        None => Ok(None),
    }
}

fn tell_up_to_date() {
    let memory = Memory::load();
    let (state, switch) = match memory.is_automatic {
        true => ("AetherVM looks for updates once a day.", "Stop looking"),
        false => ("AetherVM only looks for updates when you ask.", "Look once a day"),
    };
    let dialog = Dialog {
        kind: Kind::Info,
        title: "AetherVM is up to date".into(),
        text: format!("This is version {VERSION}. {state}"),
        buttons: vec![switch, "OK"],
        usual: 1,
        log: None,
    };
    if dialog::show(HWND::default(), dialog) == Some(0)
        && let Err(e) = (Memory { is_automatic: !memory.is_automatic, ..memory }).save()
    {
        dialog::show_error(HWND::default(), &format!("This cannot be saved.\n\n{e}"));
    }
}

/// Downloads a release, asks the user, and installs it.
fn offer(release: &Release) -> Result<(), Box<dyn Error>> {
    let own = env::current_exe()?;
    let question = |text: &str, yes| Dialog {
        kind: Kind::Info,
        title: format!("AetherVM {} is available", release.name()),
        text: format!("You have version {VERSION}. {text}"),
        buttons: vec![yes, "Later"],
        usual: 0,
        log: None,
    };
    // The installer leaves this. Somebody's own build should not be replaced.
    if !own.with_file_name("unins000.exe").exists() {
        let text = "This copy was not installed with the installer, so it cannot update itself.";
        if dialog::show(HWND::default(), question(text, "Open the website")) == Some(0) {
            let website = HSTRING::from(WEBSITE);
            unsafe { ShellExecuteW(None, None, &website, None, None, SW_SHOWNORMAL) };
        }
        return Ok(());
    }
    let installer = folder().join(release.installer());
    if open_checked(&installer, release).is_err() {
        clean_up();
        let data = download(&format!("{PLACE}{}", release.installer()), LARGEST_INSTALLER)?;
        fs::create_dir_all(folder())?;
        fs::write(&installer, data.ok_or("The installer is missing on GitHub.")?)?;
        open_checked(&installer, release)?;
    }
    let (text, yes) = if others_run(&own) {
        let text = "The update is ready. It is installed as soon as AetherVM's windows are closed \
                    and all Androids and machines are off.";
        (text, "Install on close")
    } else {
        ("The update is ready. Your Androids and machines stay as they are.", "Install")
    };
    if dialog::show(HWND::default(), question(text, yes)) != Some(0) {
        return Ok(());
    }
    wait_for_others(&own);
    // Nobody can change the file while it is open here.
    let _file = open_checked(&installer, release)?;
    Command::new(&installer)
        .args(["/SILENT", "/NORESTART", "/TASKS=", "/UPDATE=1"])
        .arg(format!("/DIR={}", own.parent().unwrap_or(Path::new("")).display()))
        .spawn()?;
    Ok(())
}

/// The new version starts like this once it is installed.
pub fn tell_done(has_android: bool) {
    clean_up();
    let dialog = Dialog {
        kind: Kind::Info,
        title: "AetherVM is updated".into(),
        text: format!("This is version {VERSION} now."),
        buttons: vec!["Open AetherVM", "Close"],
        usual: 0,
        log: None,
    };
    let machines: [&OsStr; 1] = ["--machines".as_ref()];
    if dialog::show(HWND::default(), dialog) == Some(0)
        && let Err(e) = start_program(if has_android { &[] } else { &machines })
    {
        dialog::show_error(HWND::default(), &format!("AetherVM cannot start.\n\n{e}"));
    }
}

/// Deletes downloaded installers.
fn clean_up() {
    for entry in fs::read_dir(folder()).into_iter().flatten().flatten() {
        if entry.path().extension().is_some_and(|extension| extension == "exe") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Opens the installer if it is what the release says.
fn open_checked(installer: &Path, release: &Release) -> Result<File, Box<dyn Error>> {
    let mut file = File::options().read(true).share_mode(FILE_SHARE_READ.0).open(installer)?;
    let (mut data, mut hash) = (Vec::new(), [0; 32]);
    file.read_to_end(&mut data)?;
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, &data, &mut hash).ok()? };
    let hash: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    if hash != release.sha256 {
        return Err("The update was damaged on its way. Please try again later.".into());
    }
    Ok(file)
}

/// Whether anything else of AetherVM runs, which has the same program.
fn others_run(own: &Path) -> bool {
    let own_name = own.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let own_path = own.to_string_lossy().to_lowercase();
    let mut is_found = false;
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut entry =
            PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut has_entry = Process32FirstW(list, &mut entry).is_ok();
        while has_entry && !is_found {
            let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..length]).to_lowercase();
            if name == own_name && entry.th32ProcessID != std::process::id() {
                is_found = path_of(entry.th32ProcessID).is_some_and(|path| path.to_lowercase() == own_path);
            }
            has_entry = Process32NextW(list, &mut entry).is_ok();
        }
        let _ = CloseHandle(list);
    }
    is_found
}

fn path_of(process: u32) -> Option<String> {
    let mut path = [0; 1024];
    let mut length = path.len() as u32;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let text = PWSTR(path.as_mut_ptr());
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, text, &mut length);
        let _ = CloseHandle(process);
        result.ok()?;
    }
    Some(String::from_utf16_lossy(&path[..length as usize]))
}

fn wait_for_others(own: &Path) {
    const STEP: Duration = Duration::from_secs(1);
    // An Android that restarts is gone for a moment.
    const QUIET_STEPS: u32 = 3;
    let mut quiet = if others_run(own) { 0 } else { QUIET_STEPS };
    while quiet < QUIET_STEPS {
        thread::sleep(STEP);
        quiet = if others_run(own) { 0 } else { quiet + 1 };
    }
}

/// Something of WinHTTP that has to be closed
struct Handle(*mut core::ffi::c_void);

impl Handle {
    fn new(handle: *mut core::ffi::c_void) -> windows::core::Result<Self> {
        if handle.is_null() { Err(windows::core::Error::from_win32()) } else { Ok(Self(handle)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Whether it is secure, the host, the port and the path of an address
fn split_address(address: &str) -> Option<(bool, &str, u16, &str)> {
    let (scheme, rest) = address.split_once("://")?;
    let is_secure = scheme == "https";
    let (host, path) = rest.split_at(rest.find('/')?);
    let (host, port) = match host.split_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (host, if is_secure { 443 } else { 80 }),
    };
    Some((is_secure, host, port, path))
}

/// Returns nothing if there is no such file. Windows checks the server's certificate, and never
/// goes on from a secure address to one that is not.
fn download(address: &str, most: usize) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    const PATIENCE: i32 = 15_000;
    let (is_secure, host, port, path) = split_address(address).ok_or("The address is wrong.")?;
    let (host, path) = (HSTRING::from(host), HSTRING::from(path));
    let fetch = || unsafe {
        let proxy = WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY;
        let session = WinHttpOpen(w!("AetherVM"), proxy, PCWSTR::null(), PCWSTR::null(), 0);
        let session = Handle::new(session)?;
        WinHttpSetTimeouts(session.0, PATIENCE, PATIENCE, PATIENCE, PATIENCE)?;
        let server = Handle::new(WinHttpConnect(session.0, &host, port, 0))?;
        let flags = if is_secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let (version, from) = (PCWSTR::null(), PCWSTR::null());
        let request =
            WinHttpOpenRequest(server.0, w!("GET"), &path, version, from, std::ptr::null(), flags);
        let request = Handle::new(request)?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        let (mut status, mut size) = (0u32, size_of::<u32>() as u32);
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )?;
        let (mut data, mut piece) = (Vec::new(), vec![0u8; 64 << 10]);
        while status == 200 && data.len() <= most {
            let mut read = 0;
            WinHttpReadData(request.0, piece.as_mut_ptr().cast(), piece.len() as u32, &mut read)?;
            if read == 0 {
                break;
            }
            data.extend(&piece[..read as usize]);
        }
        Ok::<_, windows::core::Error>((status, data))
    };
    let (status, data) = fetch().map_err(|e| {
        format!("GitHub cannot be reached. Please check your internet connection ({:#X}).", e.code().0)
    })?;
    match status {
        200 if data.len() <= most => Ok(Some(data)),
        200 => Err("The download is larger than expected.".into()),
        NOT_FOUND => Ok(None),
        _ => Err(format!("GitHub answers with error {status}. Please try again later.").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_describe_themselves() {
        let hash = "ab".repeat(32);
        let release = Release::parse(&format!("version = 0.10.2\r\nsha256 = {}\r\n", hash.to_uppercase())).unwrap();
        assert_eq!(release, Release { version: [0, 10, 2], sha256: hash.clone() });
        assert_eq!(release.installer(), "AetherVM-0.10.2-setup.exe");
        assert!(release.version > [0, 9, 9]);
        for version in ["1.2", "1.2.3.4", "1.2.x", "../1.2.3", ""] {
            assert_eq!(Release::parse(&format!("version={version}\nsha256={hash}")), None);
        }
        assert_eq!(Release::parse("version = 1.2.3\nsha256 = 12"), None);
        assert!(parse_version(VERSION).is_some());
    }

    #[test]
    fn looks_once_a_day() {
        let memory = Memory::parse("looked = 1000000\n");
        assert!(memory.is_automatic && !memory.is_due(1_000_000 + INTERVAL - 1));
        assert!(memory.is_due(1_000_000 + INTERVAL) && memory.is_due(5));
        assert!(Memory::parse("").is_due(now()));
        assert!(!Memory::parse("automatic = off\n").is_due(now()));
    }

    #[test]
    fn addresses_are_split() {
        assert_eq!(split_address("https://a.b/c/d"), Some((true, "a.b", 443, "/c/d")));
        assert_eq!(split_address("http://localhost:99/"), Some((false, "localhost", 99, "/")));
        assert!(split_address(PLACE).is_some_and(|parts| parts.0));
    }

    #[test]
    fn only_the_right_installer_is_taken() {
        let path = env::temp_dir().join(format!("aethervm-update-{}", std::process::id()));
        fs::write(&path, "abc").unwrap();
        let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let mut release = Release { version: [1, 0, 0], sha256: sha256.into() };
        let file = open_checked(&path, &release).unwrap();
        assert!(fs::write(&path, "abd").is_err());
        drop(file);
        release.sha256 = "00".repeat(32);
        assert!(open_checked(&path, &release).is_err());
        fs::remove_file(path).unwrap();
    }
}
