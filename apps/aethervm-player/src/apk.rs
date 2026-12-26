//! Looks into a dropped file to find out what has to be installed, and whether the app can run.
//!
//! An app is either a single APK, or a bundle: an archive with a base APK, more APKs for certain
//! processors, screens and languages, and sometimes large data files. The usual kinds of bundles
//! (.xapk, .apks and .apkm) differ only in their descriptions, which are not needed here.

use crate::zip::{self, Entry};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek};

/// Processor architectures. A name that contains another one comes first.
const ARCHITECTURES: [&str; 6] = ["x86_64", "x86", "arm64-v8a", "armeabi-v7a", "armeabi", "mips"];

const ARM_ONLY: &str =
    "This app is made for ARM phones only, and the ARM translator is not installed.";
const ONLY_32_BIT: &str =
    "This app is made for 32-bit devices only, which AetherVM does not support.";

#[derive(Debug)]
pub enum Package {
    Single,
    Bundle { apks: Vec<Entry>, data: Vec<DataFile> },
}

/// A large file that a game expects in Android's shared storage.
#[derive(Debug)]
pub struct DataFile {
    pub entry: Entry,
    /// The app it belongs to.
    pub app: String,
    pub name: String,
}

/// Finds out what to install, or why that is impossible. `runs_arm` tells whether Android has a
/// translator for 64-bit ARM code.
pub fn examine(
    file: impl Read + Seek,
    runs_arm: bool,
) -> io::Result<Result<Package, &'static str>> {
    let Some(entries) = zip::list(file)? else {
        return Ok(Err("This is not an Android app, or the file is damaged."));
    };
    if entries.iter().any(|entry| entry.name == "AndroidManifest.xml") {
        let found = entries.iter().filter_map(|entry| {
            let (architecture, file) = entry.name.strip_prefix("lib/")?.split_once('/')?;
            file.ends_with(".so").then_some(architecture)
        });
        // Android itself would install some of these apps too, but they would crash.
        return Ok(best_architecture(found, runs_arm).map(|_| Package::Single));
    }
    let data = match entries.iter().filter_map(data_file).collect() {
        Ok(data) => data,
        Err(reason) => return Ok(Err(reason)),
    };
    let apks: Vec<_> = entries.into_iter().filter(|entry| entry.name.ends_with(".apk")).collect();
    if apks.is_empty() {
        return Ok(Err("This is not an Android app."));
    }
    Ok(choose(apks, runs_arm).map(|apks| Package::Bundle { apks, data }))
}

/// Chooses the architecture Android should use, if the app contains code for certain ones only.
fn best_architecture<'a>(
    available: impl Iterator<Item = &'a str>,
    runs_arm: bool,
) -> Result<Option<&'static str>, &'static str> {
    let available: Vec<_> = available.collect();
    if available.is_empty() {
        Ok(None)
    } else if available.contains(&"x86_64") {
        Ok(Some("x86_64"))
    } else if !available.contains(&"arm64-v8a") {
        Err(ONLY_32_BIT)
    } else if runs_arm {
        Ok(Some("arm64-v8a"))
    } else {
        Err(ARM_ONLY)
    }
}

/// Leaves out the APKs of a bundle that are meant for other devices.
fn choose(mut apks: Vec<Entry>, runs_arm: bool) -> Result<Vec<Entry>, &'static str> {
    // Google's bundletool adds complete APKs for old Android versions. It also makes several
    // variants of a part, and puts the one for the newest Android version last.
    if apks.iter().any(|apk| apk.name.starts_with("splits/")) {
        let mut newest = BTreeMap::new();
        for apk in apks {
            if apk.name.starts_with("standalones/") || apk.name.starts_with("instant/") {
                continue;
            }
            let (part, variant) = split_variant(&apk.name);
            let part = part.to_string();
            if newest.get(&part).is_none_or(|(other, _)| *other < variant) {
                newest.insert(part, (variant, apk));
            }
        }
        apks = newest.into_values().map(|(_, apk)| apk).collect();
    }
    let found = apks.iter().filter_map(|apk| architecture(&apk.name));
    let best = best_architecture(found, runs_arm)?;
    apks.retain(|apk| architecture(&apk.name).is_none_or(|own| Some(own) == best));
    Ok(apks)
}

/// Splits `splits/base-master_2.apk` into its part and its variant.
fn split_variant(name: &str) -> (&str, u32) {
    let stem = name.trim_end_matches(".apk");
    stem.rsplit_once('_')
        .filter(|(part, number)| !(part.ends_with("x86") && *number == "64"))
        .and_then(|(part, number)| Some((part, number.parse().ok()?)))
        .unwrap_or((stem, 0))
}

/// The architecture an APK like `config.arm64_v8a.apk` is for.
fn architecture(name: &str) -> Option<&'static str> {
    let (part, _) = split_variant(name);
    let part = part.replace('-', "_");
    ARCHITECTURES.into_iter().find(|architecture| {
        part.strip_suffix(&architecture.replace('-', "_"))
            .is_some_and(|rest| !rest.ends_with(|c: char| c.is_alphanumeric()))
    })
}

/// Recognizes data files. Their path becomes part of a command, so it must be a plain one.
fn data_file(entry: &Entry) -> Option<Result<DataFile, &'static str>> {
    let path = entry.name.strip_prefix("Android/obb/")?;
    if path.ends_with('/') {
        return None;
    }
    let is_plain = |name: &str| {
        !name.starts_with('.')
            && !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    Some(match path.split_once('/') {
        Some((app, name)) if is_plain(app) && is_plain(name) => {
            Ok(DataFile { entry: entry.clone(), app: app.into(), name: name.into() })
        }
        _ => Err("This bundle contains a data file with an unusual name."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zip::tests::build;
    use std::io::Cursor;

    fn look(names: &[&str], runs_arm: bool) -> Result<Package, &'static str> {
        let files: Vec<_> = names.iter().map(|name| (*name, &b"data"[..])).collect();
        examine(Cursor::new(build(&files)), runs_arm).unwrap()
    }

    fn bundle(names: &[&str], runs_arm: bool) -> Vec<String> {
        match look(names, runs_arm).unwrap() {
            Package::Single => panic!("taken for a single APK"),
            Package::Bundle { apks, .. } => apks.into_iter().map(|apk| apk.name).collect(),
        }
    }

    #[test]
    fn only_apps_with_foreign_code_are_refused() {
        const MANIFEST: &str = "AndroidManifest.xml";
        let arm = "lib/arm64-v8a/libgame.so";
        let old_arm = "lib/armeabi-v7a/libgame.so";
        for runs_arm in [false, true] {
            assert!(look(&[MANIFEST, "classes.dex"], runs_arm).is_ok());
            assert!(look(&[MANIFEST, arm, "lib/x86_64/libgame.so"], runs_arm).is_ok());
            assert!(look(&[MANIFEST, old_arm], runs_arm).unwrap_err().contains("32-bit"));
            assert!(look(&["photo.jpg"], runs_arm).is_err());
            assert!(examine(Cursor::new(b"hello"), runs_arm).unwrap().is_err());
        }
        assert!(look(&[MANIFEST, arm, old_arm], true).is_ok());
        assert!(look(&[MANIFEST, arm, "lib/x86/libgame.so"], false).unwrap_err().contains("ARM"));
    }

    #[test]
    fn parts_for_other_processors_are_left_out() {
        let names = [
            "base.apk",
            "split_config.x86.apk",
            "split_config.armeabi_v7a.apk",
            "split_config.arm64_v8a.apk",
            "split_config.en.apk",
            "info.json",
        ];
        let expected = ["base.apk", "split_config.arm64_v8a.apk", "split_config.en.apk"];
        assert_eq!(bundle(&names, true), expected);
        assert!(look(&names, false).unwrap_err().contains("ARM"));
        assert!(look(&names[..3], true).unwrap_err().contains("32-bit"));
        let names = ["com.game.apk", "config.arm64_v8a.apk", "config.x86_64.apk"];
        assert_eq!(bundle(&names, true), ["com.game.apk", "config.x86_64.apk"]);
        assert_eq!(bundle(&["com.game.apk"], false), ["com.game.apk"]);
    }

    #[test]
    fn newest_variant_is_taken() {
        let names = [
            "toc.pb",
            "splits/base-master.apk",
            "splits/base-master_2.apk",
            "splits/base-master_10.apk",
            "splits/base-x86_64.apk",
            "splits/base-x86_64_2.apk",
            "splits/base-x86_2.apk",
            "splits/base-fr.apk",
            "asset-slices/levels-master.apk",
            "standalones/standalone-x86_64.apk",
        ];
        let expected = [
            "asset-slices/levels-master.apk",
            "splits/base-fr.apk",
            "splits/base-master_10.apk",
            "splits/base-x86_64_2.apk",
        ];
        assert_eq!(bundle(&names, false), expected);
    }

    #[test]
    fn data_files_need_plain_names() {
        let data = |path: &str| -> Result<(String, String), &str> {
            match look(&["base.apk", "Android/obb/com.game/", path], true)? {
                Package::Bundle { data, .. } => Ok((data[0].app.clone(), data[0].name.clone())),
                Package::Single => panic!("taken for a single APK"),
            }
        };
        let found = data("Android/obb/com.game/main.1.com.game.obb");
        assert_eq!(found, Ok(("com.game".into(), "main.1.com.game.obb".into())));
        for path in ["com.game/$(reboot)", "com.game/../x", "../x", "com.game/a/b", "x"] {
            assert!(data(&format!("Android/obb/{path}")).is_err());
        }
    }
}
