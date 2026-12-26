//! Looks into an APK, which is a ZIP archive, to find out whether this emulator can run the app.

use std::collections::BTreeSet;
use std::io::{self, Read, Seek, SeekFrom};

const END_SIZE: u64 = 22;
const MAX_COMMENT: u64 = 0xFFFF;
const ENTRY_SIZE: usize = 46;
/// Far more than any app needs for its list of files.
const MAX_DIRECTORY: u32 = 256 << 20;

/// The names of all files in an archive, or `None` if it is not one.
fn file_names(mut archive: impl Read + Seek) -> io::Result<Option<Vec<String>>> {
    let size = archive.seek(SeekFrom::End(0))?;
    let tail_start = size.saturating_sub(END_SIZE + MAX_COMMENT);
    archive.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    archive.read_to_end(&mut tail)?;
    let Some(end) = tail
        .windows(END_SIZE as usize)
        .rposition(|bytes| bytes.starts_with(b"PK\x05\x06"))
        .map(|at| &tail[at..])
    else {
        return Ok(None);
    };
    let (length, start) = (le32(end, 12), le32(end, 16));
    if start as u64 + length as u64 > size || length > MAX_DIRECTORY {
        return Ok(None);
    }
    let mut directory = vec![0; length as usize];
    archive.seek(SeekFrom::Start(start as u64))?;
    archive.read_exact(&mut directory)?;

    let mut names = Vec::new();
    let mut rest = &directory[..];
    while rest.len() >= ENTRY_SIZE && rest.starts_with(b"PK\x01\x02") {
        let [name, extra, comment] = [28, 30, 32].map(|at| le16(rest, at) as usize);
        let Some(bytes) = rest.get(ENTRY_SIZE..ENTRY_SIZE + name) else { break };
        names.push(String::from_utf8_lossy(bytes).into_owned());
        rest = rest.get(ENTRY_SIZE + name + extra + comment..).unwrap_or_default();
    }
    Ok(Some(names))
}

/// Explains why this emulator cannot run the app, if that is so. `runs_arm` tells whether Android
/// has a translator for 64-bit ARM code.
pub fn find_obstacle(
    apk: impl Read + Seek,
    runs_arm: bool,
) -> io::Result<Option<&'static str>> {
    let Some(names) = file_names(apk)? else {
        return Ok(Some("This is not an Android app, or the file is damaged."));
    };
    if !names.iter().any(|name| name == "AndroidManifest.xml") {
        let bundle = names.iter().any(|name| name.ends_with(".apk"));
        return Ok(Some(if bundle {
            "This is a bundle of several APK files. Only single APK files can be installed."
        } else {
            "This is not an Android app."
        }));
    }
    // Android itself would install these apps too, but they would crash.
    let architectures: BTreeSet<&str> = names
        .iter()
        .filter_map(|name| name.strip_prefix("lib/")?.split_once('/'))
        .filter(|(_, file)| file.ends_with(".so"))
        .map(|(architecture, _)| architecture)
        .collect();
    let arm = architectures.contains("arm64-v8a");
    Ok(if architectures.is_empty() || architectures.contains("x86_64") || arm && runs_arm {
        None
    } else if arm {
        Some("This app is made for ARM phones only, and the ARM translator is not installed.")
    } else {
        Some("This app is made for 32-bit devices only, which AetherVM does not support.")
    })
}

fn le16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn le32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn obstacle(names: &[&str], runs_arm: bool) -> Option<&'static str> {
        let mut archive = b"contents".to_vec();
        let start = archive.len() as u32;
        for name in names {
            let mut entry = [0; ENTRY_SIZE];
            entry[..4].copy_from_slice(b"PK\x01\x02");
            entry[28] = name.len() as u8;
            entry[30] = 3; // Extra field
            archive.extend(entry);
            archive.extend(name.as_bytes());
            archive.extend(b"xyz");
        }
        let length = archive.len() as u32 - start;
        archive.extend(b"PK\x05\x06\0\0\0\0\0\0\0\0");
        archive.extend(length.to_le_bytes());
        archive.extend(start.to_le_bytes());
        archive.extend(b"\x02\0hi"); // Comment
        find_obstacle(Cursor::new(archive), runs_arm).unwrap()
    }

    #[test]
    fn only_apps_with_foreign_code_are_refused() {
        const MANIFEST: &str = "AndroidManifest.xml";
        let arm = "lib/arm64-v8a/libgame.so";
        let old_arm = "lib/armeabi-v7a/libgame.so";
        for runs_arm in [false, true] {
            assert_eq!(obstacle(&[MANIFEST, "classes.dex"], runs_arm), None);
            assert_eq!(obstacle(&[MANIFEST, arm, "lib/x86_64/libgame.so"], runs_arm), None);
            assert!(obstacle(&[MANIFEST, old_arm], runs_arm).unwrap().contains("32-bit"));
            assert!(obstacle(&["base.apk"], runs_arm).unwrap().contains("bundle"));
            assert!(find_obstacle(Cursor::new(b"hello"), runs_arm).unwrap().is_some());
        }
        assert_eq!(obstacle(&[MANIFEST, arm, old_arm], true), None);
        assert!(obstacle(&[MANIFEST, arm, "lib/x86/libgame.so"], false).unwrap().contains("ARM"));
    }
}
