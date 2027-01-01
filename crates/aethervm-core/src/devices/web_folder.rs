//! Serves a folder of this computer as a web folder (WebDAV, RFC 4918), which Windows can use as a
//! network drive without a driver. The program in the machine only passes on what Windows sends,
//! see `tools_share.rs`. So what the machine may do is decided here: it can reach nothing outside
//! the folder, and change nothing if that is not wanted.

use std::fmt::Write as _;
use std::fs::{self, File, FileTimes, Metadata};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{FileTimesExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Storage::FileSystem::*;

const LONGEST_HEAD: u64 = 64 << 10;
const LONGEST_XML: u64 = 1 << 20;
/// What the machine sends although the answer is clear already is read up to this size, or else the
/// connection ends.
const MOST_IGNORED: u64 = 64 << 20;
const PIECE: usize = 256 << 10;
/// The attributes that Windows may change
const CHANGEABLE: u32 =
    FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0 | FILE_ATTRIBUTE_ARCHIVE.0;
/// How the names of files begin that are not complete yet
const UNFINISHED: &str = "~aethervm-";

/// A folder that the machine can use.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedFolder {
    pub folder: PathBuf,
    pub read_only: bool,
}

impl SharedFolder {
    /// The name that the machine sees.
    pub fn name(&self) -> String {
        match self.folder.file_name() {
            Some(name) => name.to_string_lossy().replace('\u{FFFD}', "_"),
            // A whole drive, such as "D:\"
            None => {
                let text = self.folder.to_string_lossy();
                let letter = text.trim_start_matches(r"\\?\").chars().next().filter(char::is_ascii_alphabetic);
                letter.map_or("Shared".into(), |letter| format!("Drive {letter}"))
            }
        }
    }
}

/// The number of an answer, such as 404
type Code = u16;
const DONE: Code = 200;
const CREATED: Code = 201;
const NO_CONTENT: Code = 204;
const PART: Code = 206;
const SEVERAL: Code = 207;
const BAD: Code = 400;
const FORBIDDEN: Code = 403;
const NOT_FOUND: Code = 404;
const NOT_ALLOWED: Code = 405;
const CONFLICT: Code = 409;
const EXISTS: Code = 412;
const TOO_LONG: Code = 413;
const NO_SUCH_PART: Code = 416;
const LOCKED: Code = 423;
const FAILED: Code = 500;
const UNKNOWN: Code = 501;
const DISK_FULL: Code = 507;

fn meaning(code: Code) -> &'static str {
    match code {
        DONE => "OK",
        CREATED => "Created",
        NO_CONTENT => "No Content",
        PART => "Partial Content",
        SEVERAL => "Multi-Status",
        BAD => "Bad Request",
        FORBIDDEN => "Forbidden",
        NOT_FOUND => "Not Found",
        NOT_ALLOWED => "Method Not Allowed",
        CONFLICT => "Conflict",
        EXISTS => "Precondition Failed",
        TOO_LONG => "Content Too Large",
        NO_SUCH_PART => "Range Not Satisfiable",
        LOCKED => "Locked",
        UNKNOWN => "Not Implemented",
        DISK_FULL => "Insufficient Storage",
        _ => "Internal Server Error",
    }
}

fn code_of(error: &io::Error) -> Code {
    const SHARING_VIOLATION: i32 = 32;
    const LOCK_VIOLATION: i32 = 33;
    const NO_SPACE: i32 = 112;
    match (error.raw_os_error(), error.kind()) {
        (Some(SHARING_VIOLATION | LOCK_VIOLATION), _) => LOCKED,
        (Some(NO_SPACE), _) => DISK_FULL,
        (_, ErrorKind::NotFound) => NOT_FOUND,
        (_, ErrorKind::PermissionDenied) => FORBIDDEN,
        (_, ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty) => CONFLICT,
        _ => FAILED,
    }
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|header| header.0.eq_ignore_ascii_case(name));
        found.map(|header| header.1.as_str())
    }

    /// Only the program in the machine is meant to be asked, and not a page in a browser there that
    /// gave this computer a name of its own.
    fn is_local(&self) -> bool {
        let host = self.header("Host").unwrap_or_default();
        let host = match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|digit| digit.is_ascii_digit()) => name,
            _ => host,
        };
        host.eq_ignore_ascii_case("localhost") || ["127.0.0.1", "[::1]"].contains(&host)
    }
}

struct Answer {
    code: Code,
    headers: String,
    /// An XML text, or a part of a file
    text: String,
    file: Option<(File, u64)>,
}

impl From<Code> for Answer {
    fn from(code: Code) -> Self {
        Self { code, headers: String::new(), text: String::new(), file: None }
    }
}

impl Answer {
    fn xml(code: Code, text: String) -> Self {
        let headers = "Content-Type: application/xml; charset=\"utf-8\"\r\n".into();
        Self { headers, text, ..code.into() }
    }
}

/// How much of a request's data is still to come
enum Left {
    Known(u64),
    /// It comes in pieces, each with its size, of which this much is left.
    Pieces(u64),
    End,
}

struct Body<'a, S> {
    stream: &'a mut BufReader<S>,
    left: Left,
    /// The other side waits for permission before it sends anything.
    asks_first: bool,
}

impl<S: Read + Write> Body<'_, S> {
    fn next_piece(&mut self) -> io::Result<()> {
        let bad = || io::Error::from(ErrorKind::InvalidData);
        let size = loop {
            let line = read_line(self.stream, 1000)?;
            // Each piece ends with an empty line.
            if !line.is_empty() {
                break line;
            }
        };
        let size = size.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size, 16).map_err(|_| bad())?;
        self.left = Left::Pieces(size);
        if size == 0 {
            while !read_line(self.stream, LONGEST_HEAD)?.is_empty() {}
            self.left = Left::End;
        }
        Ok(())
    }

    /// Reads what nobody was interested in. Returns false if that is too much.
    fn skip(&mut self) -> io::Result<bool> {
        if self.asks_first {
            // It may or may not come now.
            return Ok(false);
        }
        let skipped = io::copy(&mut self.by_ref().take(MOST_IGNORED), &mut io::sink())?;
        Ok(skipped < MOST_IGNORED)
    }

    fn read_xml(&mut self) -> Result<String, Code> {
        let mut text = Vec::new();
        self.by_ref().take(LONGEST_XML + 1).read_to_end(&mut text).map_err(|_| BAD)?;
        if text.len() as u64 > LONGEST_XML { Err(TOO_LONG) } else { String::from_utf8(text).map_err(|_| BAD) }
    }
}

impl<S: Read + Write> Read for Body<'_, S> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        if matches!(self.left, Left::End | Left::Known(0)) || data.is_empty() {
            return Ok(0);
        }
        if std::mem::take(&mut self.asks_first) {
            self.stream.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        if let Left::Pieces(0) = self.left {
            self.next_piece()?;
        }
        let (Left::Known(left) | Left::Pieces(left)) = &mut self.left else { return Ok(0) };
        let most = data.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
        let count = self.stream.read(&mut data[..most])?;
        if count == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        *left -= count as u64;
        Ok(count)
    }
}

fn read_line(stream: &mut impl BufRead, most: u64) -> io::Result<String> {
    let mut line = Vec::new();
    stream.take(most).read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map_err(|_| ErrorKind::InvalidData.into())
}

fn read_request(stream: &mut impl BufRead) -> io::Result<Request> {
    let mut head = stream.take(LONGEST_HEAD);
    let first = read_line(&mut head, LONGEST_HEAD)?;
    let mut words = first.split(' ');
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return Err(ErrorKind::InvalidData.into());
    };
    let mut headers = Vec::new();
    loop {
        let line = read_line(&mut head, LONGEST_HEAD)?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Ok(Request { method: method.into(), path: path_of(target).into(), headers })
}

/// Answers everything that comes over this connection, until it ends. `shared` tells what is shared
/// at the moment.
pub fn serve<S: Read + Write>(stream: S, shared: impl Fn() -> Option<SharedFolder>) -> io::Result<()> {
    let mut stream = BufReader::with_capacity(PIECE, stream);
    loop {
        let request = read_request(&mut stream)?;
        let length = request.header("Content-Length").map(str::parse);
        let in_pieces = request.header("Transfer-Encoding").is_some();
        let left = match length {
            _ if in_pieces => Left::Pieces(0),
            None => Left::End,
            Some(Ok(length)) => Left::Known(length),
            Some(Err(_)) => return Err(ErrorKind::InvalidData.into()),
        };
        let asks_first = request.header("Expect").is_some() && !matches!(left, Left::End | Left::Known(0));
        let mut body = Body { stream: &mut stream, left, asks_first };
        let answer = match shared() {
            _ if !request.is_local() => Err(FORBIDDEN),
            Some(shared) => answer(&shared, &request, &mut body),
            None => Err(NOT_FOUND),
        };
        let goes_on = body.skip()?
            && !request.header("Connection").is_some_and(|it| it.eq_ignore_ascii_case("close"));
        let answer = answer.unwrap_or_else(Answer::from);
        send(stream.get_mut(), &request, answer, goes_on)?;
        if !goes_on {
            return Ok(());
        }
    }
}

fn send(stream: &mut impl Write, request: &Request, answer: Answer, goes_on: bool) -> io::Result<()> {
    let Answer { code, headers, text, file } = answer;
    let size = file.as_ref().map_or(text.len() as u64, |file| file.1);
    let connection = if goes_on { "" } else { "Connection: close\r\n" };
    let date = web_date(SystemTime::now());
    let size_line = if code == NO_CONTENT { String::new() } else { format!("Content-Length: {size}\r\n") };
    let head = format!(
        "HTTP/1.1 {code} {}\r\nDate: {date}\r\nServer: AetherVM\r\n{connection}{headers}{size_line}\r\n",
        meaning(code)
    );
    stream.write_all(head.as_bytes())?;
    if request.method == "HEAD" {
        return Ok(());
    }
    match file {
        None => stream.write_all(text.as_bytes()),
        Some((file, size)) => {
            let mut piece = vec![0; PIECE];
            let mut file = file.take(size);
            let mut left = size;
            while left > 0 {
                let count = file.read(&mut piece)?;
                if count == 0 {
                    // It became shorter, and ending the connection is the only way to tell.
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                stream.write_all(&piece[..count])?;
                left -= count as u64;
            }
            Ok(())
        }
    }
}

/// The path in an address, which may be complete.
fn path_of(target: &str) -> &str {
    let path = match target.split_once("://") {
        Some((scheme, rest)) if !scheme.contains('/') => rest.find('/').map_or("/", |at| &rest[at..]),
        _ => target,
    };
    path.split(['?', '#']).next().unwrap_or_default()
}

fn decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte == b'%' {
            let digits = std::str::from_utf8(rest.get(..2)?).ok()?;
            if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
                return None;
            }
            bytes.push(u8::from_str_radix(digits, 16).ok()?);
            rest = &rest[2..];
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

fn encode(name: &str) -> String {
    let mut text = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => text.push(byte as char),
            _ => {
                let _ = write!(text, "%{byte:02X}");
            }
        }
    }
    text
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Whether Windows takes this as the name of a file, and as nothing else.
pub(super) fn is_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let is_numbered = |kind: &str| {
        let mut rest = stem.strip_prefix(kind).unwrap_or_default().chars();
        matches!((rest.next(), rest.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
    };
    let is_device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || is_numbered("COM")
        || is_numbered("LPT");
    !name.is_empty()
        && !name.ends_with(['.', ' ']) // Also "." and ".."
        && !name.contains(|c: char| c < ' ' || r#"\/:*?"<>|"#.contains(c))
        && !is_device
        && !name.starts_with(UNFINISHED)
}

/// What a path in an address stands for.
enum Place {
    /// What has the shared folder in it
    Above,
    /// The shared folder, or something in it that may not exist
    Inside(PathBuf),
}

/// The real path of the shared folder. With that kind of path, Windows takes names as they are.
pub(super) fn root_of(shared: &SharedFolder) -> Result<PathBuf, Code> {
    fs::canonicalize(&shared.folder).map_err(|_| NOT_FOUND)
}

fn find(shared: &SharedFolder, path: &str) -> Result<Place, Code> {
    let mut names = Vec::new();
    for name in path.split('/').filter(|name| !name.is_empty()) {
        names.push(decode(name).ok_or(BAD)?);
    }
    let Some((first, names)) = names.split_first() else { return Ok(Place::Above) };
    if first.to_lowercase() != shared.name().to_lowercase() {
        return Err(NOT_FOUND);
    }
    if !names.iter().all(|name| is_name(name)) {
        return Err(NOT_FOUND);
    }
    let root = root_of(shared)?;
    let mut place = root.clone();
    place.extend(names);
    if !stays_inside(&root, &place) {
        return Err(FORBIDDEN);
    }
    Ok(Place::Inside(place))
}

/// Whether the place is still in the folder after following all links. The last part of it that
/// exists decides.
pub(super) fn stays_inside(root: &Path, place: &Path) -> bool {
    for part in place.ancestors().take_while(|part| part.starts_with(root)) {
        match fs::symlink_metadata(part) {
            Ok(_) => return fs::canonicalize(part).is_ok_and(|real| real.starts_with(root)),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

fn answer<S: Read + Write>(
    shared: &SharedFolder,
    request: &Request,
    body: &mut Body<S>,
) -> Result<Answer, Code> {
    const READING: &str = "OPTIONS, GET, HEAD, PROPFIND";
    const ALL: &str = "OPTIONS, GET, HEAD, PROPFIND, PROPPATCH, PUT, DELETE, MKCOL, MOVE, COPY, LOCK, UNLOCK";
    let method = request.method.as_str();
    if method == "OPTIONS" {
        let allowed = if shared.read_only { READING } else { ALL };
        // Windows looks for the third line.
        let headers = format!("Allow: {allowed}\r\nDAV: 1, 2\r\nMS-Author-Via: DAV\r\nAccept-Ranges: bytes\r\n");
        return Ok(Answer { headers, ..DONE.into() });
    }
    let place = find(shared, &request.path)?;
    if method == "PROPFIND" {
        return list(shared, &place, request.header("Depth").unwrap_or("infinity"));
    }
    let Place::Inside(place) = place else { return Err(FORBIDDEN) };
    if matches!(method, "GET" | "HEAD") {
        return read(&place, request);
    }
    if !ALL.split(", ").any(|known| known == method) {
        return Err(UNKNOWN);
    }
    if shared.read_only {
        return Err(FORBIDDEN);
    }
    let is_root = place == root_of(shared)?;
    match method {
        "LOCK" => lock(&place, request, &body.read_xml()?),
        "UNLOCK" => Ok(NO_CONTENT.into()),
        "PROPPATCH" => change(&place, request, &body.read_xml()?),
        _ if is_root => Err(FORBIDDEN),
        "PUT" => store(&place, body),
        "MKCOL" => {
            if place.exists() {
                return Err(NOT_ALLOWED);
            }
            fs::create_dir(&place).map_err(|e| if code_of(&e) == NOT_FOUND { CONFLICT } else { code_of(&e) })?;
            Ok(CREATED.into())
        }
        "DELETE" => {
            let is_folder = fs::symlink_metadata(&place).map_err(|e| code_of(&e))?.is_dir();
            let deleted = if is_folder { fs::remove_dir_all(&place) } else { fs::remove_file(&place) };
            deleted.map_err(|e| code_of(&e))?;
            Ok(NO_CONTENT.into())
        }
        _ => relocate(shared, &place, request),
    }
}

/// Renames, moves or copies.
fn relocate(shared: &SharedFolder, from: &Path, request: &Request) -> Result<Answer, Code> {
    let target = request.header("Destination").ok_or(BAD)?;
    let Place::Inside(to) = find(shared, path_of(target))? else { return Err(FORBIDDEN) };
    let is_folder = fs::metadata(from).map_err(|e| code_of(&e))?.is_dir();
    if !to.parent().is_some_and(Path::is_dir) {
        return Err(CONFLICT);
    }
    // Changing only capital letters is fine.
    let is_same = fs::canonicalize(&to).is_ok_and(|to| fs::canonicalize(from).is_ok_and(|from| from == to));
    let exists = to.exists() && !is_same;
    let may_replace = !request.header("Overwrite").is_some_and(|it| it.eq_ignore_ascii_case("F"));
    if exists && (!may_replace || is_folder || to.is_dir()) {
        return Err(EXISTS); // A whole folder is never replaced.
    }
    if request.method == "MOVE" {
        fs::rename(from, &to).map_err(|e| code_of(&e))?;
    } else if is_same || to.starts_with(from) {
        return Err(FORBIDDEN);
    } else {
        copy(from, &to).map_err(|e| code_of(&e))?;
    }
    Ok(if exists { NO_CONTENT } else { CREATED }.into())
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if !from.is_dir() {
        return fs::copy(from, to).map(|_| ());
    }
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        // Links could lead anywhere.
        if !entry.file_type()?.is_symlink() {
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn read(place: &Path, request: &Request) -> Result<Answer, Code> {
    let data = fs::metadata(place).map_err(|e| code_of(&e))?;
    if data.is_dir() {
        return Err(FORBIDDEN);
    }
    let mut file = File::open(place).map_err(|e| code_of(&e))?;
    let size = file.metadata().map_err(|e| code_of(&e))?.len();
    let mut headers = format!(
        "Content-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nETag: {}\r\nLast-Modified: {}\r\n",
        tag_of(&data),
        web_date(time_of(data.last_write_time()))
    );
    let (code, size) = match request.header("Range").and_then(|range| part_of(range, size)) {
        None => (DONE, size),
        Some(None) => {
            let headers = format!("Content-Range: bytes */{size}\r\n");
            return Ok(Answer { headers, ..NO_SUCH_PART.into() });
        }
        Some(Some((first, last))) => {
            file.seek(SeekFrom::Start(first)).map_err(|e| code_of(&e))?;
            let _ = write!(headers, "Content-Range: bytes {first}-{last}/{size}\r\n");
            (PART, last - first + 1)
        }
    };
    Ok(Answer { headers, file: Some((file, size)), ..code.into() })
}

/// The first and last byte that are wanted, or nothing inside if there are none such. Everything is
/// sent if the range makes no sense, or if there are several.
fn part_of(range: &str, size: u64) -> Option<Option<(u64, u64)>> {
    let (first, last) = range.strip_prefix("bytes=")?.split_once('-')?;
    let (first, last) = match (first.trim(), last.trim()) {
        ("", count) => (size.saturating_sub(count.parse().ok()?), u64::MAX),
        (first, "") => (first.parse().ok()?, u64::MAX),
        (first, last) => (first.parse().ok()?, last.parse().ok()?),
    };
    if first > last {
        return None;
    }
    Some((first < size).then(|| (first, last.min(size - 1))))
}

/// Deletes a file that did not get complete.
struct Unfinished(PathBuf);

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Writes a file. What was there before stays until all data has arrived.
fn store(place: &Path, body: &mut impl Read) -> Result<Answer, Code> {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let old = fs::metadata(place).ok();
    if old.as_ref().is_some_and(Metadata::is_dir) {
        return Err(NOT_ALLOWED);
    }
    if old.as_ref().is_some_and(|old| old.permissions().readonly()) {
        return Err(FORBIDDEN);
    }
    let folder = place.parent().filter(|folder| folder.is_dir()).ok_or(CONFLICT)?;
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    let new = folder.join(format!("{UNFINISHED}{}-{number}.tmp", std::process::id()));
    let mut file = File::create_new(&new).map_err(|e| code_of(&e))?;
    let new = Unfinished(new);
    let mut piece = vec![0; PIECE];
    loop {
        let count = body.read(&mut piece).map_err(|_| BAD)?;
        if count == 0 {
            break;
        }
        file.write_all(&piece[..count]).map_err(|e| code_of(&e))?;
    }
    drop(file);
    if old.is_some() {
        // Keeps its permissions and when it was made. Not every file system can do that.
        let [target, source] = [place, &new.0].map(HSTRING::from);
        let flags = REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS;
        let replaced = unsafe { ReplaceFileW(&target, &source, PCWSTR::null(), flags, None, None) };
        if replaced.is_err() {
            fs::rename(&new.0, place).map_err(|e| code_of(&e))?;
        }
    } else {
        fs::rename(&new.0, place).map_err(|e| code_of(&e))?;
    }
    Ok(if old.is_some() { NO_CONTENT } else { CREATED }.into())
}

/// Windows wants a lock before it changes a file. Nobody else uses this way in, so each gets one.
fn lock(place: &Path, request: &Request, xml: &str) -> Result<Answer, Code> {
    static NUMBER: AtomicU32 = AtomicU32::new(1);
    let is_new = !place.exists();
    if is_new {
        let made = File::create_new(place);
        made.map_err(|e| if code_of(&e) == NOT_FOUND { CONFLICT } else { code_of(&e) })?;
    }
    // Without a description, this keeps the lock that it names.
    let known = request.header("If").filter(|_| xml.is_empty());
    let known = known.and_then(|it| Some(it.split_once("(<")?.1.split_once('>')?.0));
    let token = match known {
        Some(known) if known.starts_with("opaquelocktoken:") => escape(known),
        _ => {
            let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            let number = NUMBER.fetch_add(1, Ordering::Relaxed);
            format!("opaquelocktoken:{number:08x}-0000-4000-8000-{:012x}", time.as_millis())
        }
    };
    let owner = value_of(xml, "owner").map(|owner| format!("<D:owner>{owner}</D:owner>"));
    let text = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:prop xmlns:D=\"DAV:\"><D:lockdiscovery><D:activelock>\
         <D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth>{}\
         <D:timeout>Second-3600</D:timeout><D:locktoken><D:href>{token}</D:href></D:locktoken>\
         <D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock></D:lockdiscovery></D:prop>",
        owner.unwrap_or_default(),
        escape(&request.path),
    );
    let mut answer = Answer::xml(if is_new { CREATED } else { DONE }, text);
    let _ = write!(answer.headers, "Lock-Token: <{token}>\r\n");
    Ok(answer)
}

/// The text in an element of this name, if it has no others in it.
fn value_of<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let at = xml.match_indices(name).map(|(at, _)| at).find(|&at| {
        let before = xml[..at].rsplit('<').next().unwrap_or_default();
        let is_start = before.is_empty() || (before.ends_with(':') && !before.starts_with('/'));
        is_start && xml[at + name.len()..].starts_with(['>', ' '])
    })?;
    let (_, rest) = xml[at..].split_once('>')?;
    let (value, after) = rest.split_once('<')?;
    after.starts_with('/').then(|| value.trim())
}

/// Changes the times and attributes of a file, as Windows does after copying one.
fn change(place: &Path, request: &Request, xml: &str) -> Result<Answer, Code> {
    const NAMES: [&str; 4] =
        ["Win32CreationTime", "Win32LastAccessTime", "Win32LastModifiedTime", "Win32FileAttributes"];
    let data = fs::metadata(place).map_err(|e| code_of(&e))?;
    let values = NAMES.map(|name| value_of(xml, name));
    let times = [0, 1, 2].map(|i| values[i].and_then(parse_web_date));
    let changed = (|| {
        if data.is_file() && times.iter().any(Option::is_some) {
            let mut new = FileTimes::new();
            let [created, accessed, modified] = times;
            new = created.map_or(new, |time| new.set_created(time));
            new = accessed.map_or(new, |time| new.set_accessed(time));
            new = modified.map_or(new, |time| new.set_modified(time));
            let was_fixed = data.permissions().readonly();
            if was_fixed {
                set_attributes(place, data.file_attributes() & !FILE_ATTRIBUTE_READONLY.0)?;
            }
            let result = File::options().write(true).open(place).and_then(|file| file.set_times(new));
            if was_fixed {
                set_attributes(place, data.file_attributes())?;
            }
            result?;
        }
        match values[3].and_then(|value| u32::from_str_radix(value, 16).ok()) {
            Some(new) => {
                set_attributes(place, data.file_attributes() & !CHANGEABLE | new & CHANGEABLE)
            }
            None => Ok(()),
        }
    })();
    let code = changed.map_or_else(|e: io::Error| code_of(&e), |()| DONE);
    let mut names = String::new();
    for (name, _) in NAMES.iter().zip(values).filter(|(_, value)| value.is_some()) {
        let _ = write!(names, "<Z:{name}/>");
    }
    let text = format!(
        "{START}<D:response><D:href>{}</D:href><D:propstat><D:prop>{names}</D:prop>\
         <D:status>HTTP/1.1 {code} {}</D:status></D:propstat></D:response></D:multistatus>",
        escape(&request.path),
        meaning(code),
    );
    Ok(Answer::xml(SEVERAL, text))
}

pub(super) fn set_attributes(place: &Path, attributes: u32) -> io::Result<()> {
    const KNOWN: u32 = CHANGEABLE | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0;
    let attributes = match attributes & KNOWN {
        0 => FILE_ATTRIBUTE_NORMAL,
        some => FILE_FLAGS_AND_ATTRIBUTES(some),
    };
    Ok(unsafe { SetFileAttributesW(&HSTRING::from(place), attributes) }?)
}

const START: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
    <D:multistatus xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\">";

/// Describes something, and what is in it if `depth` is 1.
fn list(shared: &SharedFolder, place: &Place, depth: &str) -> Result<Answer, Code> {
    let has_contents = match depth {
        "0" => false,
        "1" => true,
        _ => return Err(FORBIDDEN), // Could take very long.
    };
    let mut text = String::from(START);
    let root = root_of(shared)?;
    let root_data = fs::metadata(&root).map_err(|e| code_of(&e))?;
    let root_path = format!("/{}/", encode(&shared.name()));
    match place {
        Place::Above => {
            describe(&mut text, "/", &root_data, None);
            if has_contents {
                describe(&mut text, &root_path, &root_data, None);
            }
        }
        Place::Inside(place) => {
            let data = fs::metadata(place).map_err(|e| code_of(&e))?;
            let mut path = root_path;
            for name in place.strip_prefix(&root).map_err(|_| FAILED)? {
                let _ = write!(path, "{}/", encode(&name.to_string_lossy()));
            }
            if !data.is_dir() {
                path.pop();
            }
            describe(&mut text, &path, &data, data.is_dir().then(|| free_space(place)).flatten());
            let entries = (has_contents && data.is_dir()).then(|| fs::read_dir(place)).transpose();
            for entry in entries.map_err(|e| code_of(&e))?.into_iter().flatten().flatten() {
                let Some((name, mut data)) = entry.file_name().into_string().ok().zip(entry.metadata().ok())
                else {
                    continue;
                };
                // Others could not be opened.
                if !is_name(&name) {
                    continue;
                }
                if data.is_symlink() {
                    let Ok(target) = fs::canonicalize(entry.path()) else { continue };
                    let Ok(target_data) = fs::metadata(&target) else { continue };
                    if !target.starts_with(&root) {
                        continue;
                    }
                    data = target_data;
                }
                let end = if data.is_dir() { "/" } else { "" };
                describe(&mut text, &format!("{path}{}{end}", encode(&name)), &data, None);
            }
        }
    }
    text += "</D:multistatus>";
    Ok(Answer::xml(SEVERAL, text))
}

/// The free and used bytes of the drive
pub(super) fn free_space(folder: &Path) -> Option<(u64, u64)> {
    let (mut free, mut size) = (0, 0);
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(folder), Some(&mut free), Some(&mut size), None) }.ok()?;
    Some((free, size.saturating_sub(free)))
}

/// Windows only takes lists up to a certain size, so this tells no more than necessary.
fn describe(text: &mut String, path: &str, data: &Metadata, space: Option<(u64, u64)>) {
    let _ = write!(text, "<D:response><D:href>{path}</D:href><D:propstat><D:prop>");
    if data.is_dir() {
        *text += "<D:resourcetype><D:collection/></D:resourcetype>";
    } else {
        let _ = write!(text, "<D:resourcetype/><D:getcontentlength>{}</D:getcontentlength>", data.len());
        let _ = write!(text, "<D:getetag>{}</D:getetag>", tag_of(data));
    }
    let created = iso_date(time_of(data.creation_time()));
    let modified = web_date(time_of(data.last_write_time()));
    let _ = write!(text, "<D:creationdate>{created}</D:creationdate><D:getlastmodified>{modified}</D:getlastmodified>");
    const FOLDER: u32 = FILE_ATTRIBUTE_DIRECTORY.0;
    let attributes = data.file_attributes() & (CHANGEABLE | FOLDER);
    let _ = write!(text, "<Z:Win32FileAttributes>{attributes:08X}</Z:Win32FileAttributes>");
    if let Some((free, used)) = space {
        let _ = write!(
            text,
            "<D:quota-available-bytes>{free}</D:quota-available-bytes><D:quota-used-bytes>{used}</D:quota-used-bytes>"
        );
    }
    *text += "</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>";
}

fn tag_of(data: &Metadata) -> String {
    format!("\"{:x}-{:x}\"", data.len(), data.last_write_time())
}

/// Seconds between the years 1601 and 1970
const TO_1970: u64 = 11_644_473_600;

pub(super) fn time_of(file_time: u64) -> SystemTime {
    let time = Duration::new(file_time / 10_000_000, (file_time % 10_000_000) as u32 * 100);
    UNIX_EPOCH + time.saturating_sub(Duration::from_secs(TO_1970))
}

const MONTHS: [&str; 12] =
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Year, month, day, hour, minute and second, and the day of the week from Thursday on
fn parts_of(time: SystemTime) -> ([u64; 6], usize) {
    let seconds = time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Counted in eras of 400 years that begin in March, so that leap days come last.
    let day = days + 719_468;
    let (era, day) = (day / 146_097, day % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u64::from(month <= 2);
    ([year, month, day, rest / 3600, rest / 60 % 60, rest % 60], (days % 7) as usize)
}

fn web_date(time: SystemTime) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let ([year, month, day, hour, minute, second], weekday) = parts_of(time);
    let (weekday, month) = (DAYS[weekday], MONTHS[month as usize - 1]);
    format!("{weekday}, {day:02} {month} {year:04} {hour:02}:{minute:02}:{second:02} GMT")
}

fn iso_date(time: SystemTime) -> String {
    let ([year, month, day, hour, minute, second], _) = parts_of(time);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn parse_web_date(text: &str) -> Option<SystemTime> {
    let words: Vec<_> = text.split([' ', ':']).collect();
    let &[_, day, month, year, hour, minute, second, "GMT"] = words.as_slice() else { return None };
    let month = MONTHS.iter().position(|known| *known == month)? as u64 + 1;
    let [day, year, hour, minute, second] = [day, year, hour, minute, second].map(|it| it.parse::<u64>());
    let (day, year, hour, minute, second) = (day.ok()?, year.ok()?, hour.ok()?, minute.ok()?, second.ok()?);
    if !(1970..3000).contains(&year) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let (from_march, year) = if month > 2 { (month - 3, year) } else { (month + 9, year - 1) };
    let days = year * 365 + year / 4 - year / 100 + year / 400 + (153 * from_march + 2) / 5 + day - 1;
    let seconds = days.checked_sub(719_468)? * 86_400 + hour * 3600 + minute * 60 + second;
    Some(UNIX_EPOCH + Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends these requests one after the other, and keeps the answers.
    struct Talk {
        requests: io::Cursor<Vec<u8>>,
        answers: Vec<u8>,
    }

    impl Read for Talk {
        fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
            self.requests.read(data)
        }
    }

    impl Write for Talk {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.answers.write(data)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Bench {
        base: PathBuf,
        shared: SharedFolder,
    }

    impl Bench {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join(format!("aethervm-web-{name}-{}", std::process::id()));
            let folder = base.join("My Bücher");
            fs::create_dir_all(folder.join("inner")).unwrap();
            fs::write(folder.join("a & b.txt"), "0123456789").unwrap();
            fs::write(base.join("secret.txt"), "secret").unwrap();
            Self { base, shared: SharedFolder { folder, read_only: false } }
        }

        fn raw(&self, request: String) -> String {
            let mut talk = Talk { requests: io::Cursor::new(request.into_bytes()), answers: Vec::new() };
            let _ = serve(&mut talk, || Some(self.shared.clone()));
            String::from_utf8(talk.answers).unwrap()
        }

        /// Returns the code and the rest of the answer. `path` is in the shared folder.
        fn ask(&self, method: &str, path: &str, headers: &str, body: &str) -> (Code, String) {
            let size = body.len();
            let answer = self.raw(format!(
                "{method} /My%20B%C3%BCcher{path} HTTP/1.1\r\nHost: localhost:5658\r\n{headers}Content-Length: {size}\r\n\r\n{body}"
            ));
            (answer[9..12].parse().unwrap(), answer)
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn files_are_listed_and_read() {
        let bench = Bench::new("read");
        let (code, text) = bench.ask("PROPFIND", "", "Depth: 1\r\n", "");
        assert_eq!(code, SEVERAL);
        for part in [
            "<D:href>/My%20B%C3%BCcher/</D:href>",
            "<D:href>/My%20B%C3%BCcher/inner/</D:href>",
            "<D:href>/My%20B%C3%BCcher/a%20%26%20b.txt</D:href>",
            "<D:getcontentlength>10</D:getcontentlength>",
            "<D:quota-available-bytes>",
        ] {
            assert!(text.contains(part), "{part} {text}");
        }
        assert_eq!(text.matches("<D:response>").count(), 3);
        assert_eq!(bench.ask("PROPFIND", "", "", "").0, FORBIDDEN);
        assert_eq!(bench.ask("PROPFIND", "/missing", "Depth: 0\r\n", "").0, NOT_FOUND);
        assert_eq!(bench.ask("PROPFIND", "s", "Depth: 0\r\n", "").0, NOT_FOUND);

        let file = "/a%20%26%20b.txt";
        assert!(bench.ask("GET", file, "", "").1.ends_with("\r\n\r\n0123456789"));
        assert!(bench.ask("HEAD", file, "", "").1.ends_with("Content-Length: 10\r\n\r\n"));
        for (range, code, end) in
            [("2-4", PART, "\r\n\r\n234"), ("7-99", PART, "\n789"), ("-3", PART, "\n789"), ("10-", NO_SUCH_PART, "\n\r\n")]
        {
            let answer = bench.ask("GET", file, &format!("Range: bytes={range}\r\n"), "");
            assert!(answer.0 == code && answer.1.ends_with(end), "{range} {answer:?}");
        }
        // Two requests over one connection
        let one = "OPTIONS / HTTP/1.1\r\nHost: localhost\r\n\r\n";
        assert_eq!(bench.raw(one.repeat(2)).matches("DAV: 1, 2\r\n").count(), 2);
    }

    #[test]
    fn files_are_changed() {
        let bench = Bench::new("write");
        let folder = &bench.shared.folder;
        let read = |name: &str| fs::read_to_string(folder.join(name)).unwrap();
        assert_eq!(bench.ask("PUT", "/inner/new.txt", "", "first").0, CREATED);
        assert_eq!(bench.ask("PUT", "/inner/new.txt", "", "second one").0, NO_CONTENT);
        assert_eq!(read("inner/new.txt"), "second one");
        assert_eq!(bench.ask("PUT", "/none/new.txt", "", "x").0, CONFLICT);

        // In pieces, and after asking
        let text = bench.raw(
            "PUT /My%20B%C3%BCcher/pieces HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\n\
             Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\nA;x=y\r\n, everyone\r\n0\r\n\r\n"
                .into(),
        );
        assert!(text.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 "), "{text}");
        assert_eq!(read("pieces"), "hello, everyone");

        // One that does not arrive completely changes nothing.
        bench.raw(
            "PUT /My%20B%C3%BCcher/pieces HTTP/1.1\r\nHost: localhost\r\nContent-Length: 99\r\n\r\nhalf".into(),
        );
        assert_eq!(read("pieces"), "hello, everyone");
        assert!(fs::read_dir(folder).unwrap().all(|it| !it.unwrap().file_name().to_string_lossy().starts_with('~')));

        let to = |name: &str| format!("Destination: http://localhost:5658/My%20B%C3%BCcher/{name}\r\nOverwrite: F\r\n");
        assert_eq!(bench.ask("MKCOL", "/made", "", "").0, CREATED);
        assert_eq!(bench.ask("MKCOL", "/made", "", "").0, NOT_ALLOWED);
        assert_eq!(bench.ask("MOVE", "/pieces", &to("made/moved"), "").0, CREATED);
        assert_eq!(bench.ask("MOVE", "/made/moved", &to("made/Moved"), "").0, CREATED);
        assert_eq!(bench.ask("COPY", "/made", &to("copy"), "").0, CREATED);
        assert_eq!(bench.ask("COPY", "/made", &to("made/made"), "").0, FORBIDDEN);
        assert_eq!(bench.ask("MOVE", "/made", &to("copy"), "").0, EXISTS);
        assert_eq!(read("copy/Moved"), "hello, everyone");
        assert_eq!(bench.ask("DELETE", "/made", "", "").0, NO_CONTENT);
        assert!(!folder.join("made").exists());

        let xml = "<D:propertyupdate xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\"><D:set><D:prop>\
                   <Z:Win32LastModifiedTime>Tue, 29 Feb 2000 12:34:56 GMT</Z:Win32LastModifiedTime>\
                   <Z:Win32FileAttributes>00000021</Z:Win32FileAttributes></D:prop></D:set></D:propertyupdate>";
        assert!(bench.ask("PROPPATCH", "/copy/Moved", "", xml).1.contains("HTTP/1.1 200 OK"));
        let data = fs::metadata(folder.join("copy/Moved")).unwrap();
        assert_eq!(web_date(data.modified().unwrap()), "Tue, 29 Feb 2000 12:34:56 GMT");
        assert_eq!(data.file_attributes() & CHANGEABLE, 0x21);
        assert_eq!(bench.ask("PUT", "/copy/Moved", "", "x").0, FORBIDDEN);
        bench.ask("PROPPATCH", "/copy/Moved", "", &xml.replace("00000021", "00000020"));

        let (code, text) = bench.ask("LOCK", "/locked", "", "<D:lockinfo xmlns:D=\"DAV:\"></D:lockinfo>");
        assert!(code == CREATED && text.contains("Lock-Token: <opaquelocktoken:"));
        assert_eq!(bench.ask("UNLOCK", "/locked", "", "").0, NO_CONTENT);
    }

    #[test]
    fn nothing_outside_can_be_reached() {
        let mut bench = Bench::new("outside");
        let outside = bench.base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("x.txt"), "secret").unwrap();
        let link = bench.shared.folder.join("link");
        // A link of this kind needs no special rights.
        let made = std::process::Command::new("cmd").args(["/d", "/c", "mklink", "/J"]).arg(&link).arg(&outside).output();
        assert!(made.unwrap().status.success());

        let paths = [
            "/../secret.txt", "/%2e%2e/secret.txt", "/..%2Fsecret.txt", "/..%5Csecret.txt", "/inner/../../secret.txt",
            "/C:%5CWindows%5Cwin.ini", "/a%20%26%20b.txt:stream", "/NUL", "/com1.txt", "/inner./x", "/x%00", "/link/x.txt",
            "/link/new.txt", "/link", "/%ff", "/%2", "/.../x", "/~aethervm-1-1.tmp",
        ];
        for path in paths {
            for method in ["GET", "PUT", "DELETE", "MKCOL", "LOCK", "PROPFIND", "PROPPATCH"] {
                let (code, text) = bench.ask(method, path, "Depth: 1\r\n", "");
                assert!([BAD, FORBIDDEN, NOT_FOUND].contains(&code), "{method} {path} {code}");
                assert!(!text.contains("secret") || path.contains("secret"), "{method} {path}");
            }
            let target = format!("Destination: http://localhost/My%20B%C3%BCcher{path}\r\n");
            for method in ["MOVE", "COPY"] {
                let code = bench.ask(method, "/a%20%26%20b.txt", &target, "").0;
                assert!([BAD, FORBIDDEN, NOT_FOUND].contains(&code), "{method} {path} {code}");
            }
        }
        assert!(!bench.ask("PROPFIND", "", "Depth: 1\r\n", "").1.contains("link"));
        for method in ["DELETE", "MOVE", "PUT", "MKCOL"] {
            assert_eq!(bench.ask(method, "", "Destination: /My%20B%C3%BCcher/x\r\n", "").0, FORBIDDEN);
        }
        assert_eq!(fs::read_to_string(outside.join("x.txt")).unwrap(), "secret");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&bench.base).unwrap().count(), 3);

        // A page in the machine's browser that says it is somebody else
        let text = bench.raw("GET /My%20B%C3%BCcher/a%20%26%20b.txt HTTP/1.1\r\nHost: evil.example\r\n\r\n".into());
        assert!(text.starts_with("HTTP/1.1 403"));

        // Nothing can be changed if that is not wanted.
        bench.shared.read_only = true;
        let target = "Destination: http://localhost/My%20B%C3%BCcher/new\r\n";
        for method in ["PUT", "DELETE", "MKCOL", "LOCK", "PROPPATCH", "MOVE", "COPY"] {
            for path in ["/a%20%26%20b.txt", "/new"] {
                assert_eq!(bench.ask(method, path, target, "x").0, FORBIDDEN, "{method}");
            }
        }
        assert_eq!(bench.ask("GET", "/a%20%26%20b.txt", "", "").0, DONE);
        assert_eq!(fs::read_dir(&bench.shared.folder).unwrap().count(), 3);
        fs::remove_dir(link).unwrap();
    }

    /// For trying it with Windows' own network drives: shares the folder in AETHERVM_TEST_FOLDER on
    /// port 5658 of this computer for AETHERVM_TEST_SECONDS.
    #[test]
    #[ignore]
    fn serves_on_a_port() {
        let Ok(folder) = std::env::var("AETHERVM_TEST_FOLDER") else { return };
        let seconds = std::env::var("AETHERVM_TEST_SECONDS").unwrap().parse().unwrap();
        for address in ["127.0.0.1:5658", "[::1]:5658"] {
            let listener = std::net::TcpListener::bind(address).unwrap();
            let shared = SharedFolder { folder: folder.clone().into(), read_only: false };
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let shared = shared.clone();
                    std::thread::spawn(move || serve(stream, || Some(shared.clone())));
                }
            });
        }
        std::thread::sleep(Duration::from_secs(seconds));
    }

    #[test]
    fn dates_go_both_ways() {
        for (seconds, text) in [
            (0, "Thu, 01 Jan 1970 00:00:00 GMT"),
            (951_782_399, "Mon, 28 Feb 2000 23:59:59 GMT"),
            (1_798_761_600, "Fri, 01 Jan 2027 00:00:00 GMT"),
        ] {
            let time = UNIX_EPOCH + Duration::from_secs(seconds);
            assert_eq!((web_date(time).as_str(), parse_web_date(text)), (text, Some(time)));
        }
        assert_eq!(parse_web_date("yesterday"), None);
    }
}
