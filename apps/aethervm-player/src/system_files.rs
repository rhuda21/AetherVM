//! Adds files to Android's `/system` while it boots, without changing the image.
//!
//! The files go on a spare partition. The ramdisk tells Android's `init` to lay them over the
//! system's own directories.

use crate::disk_image;
use crate::erofs::{self, Node};
use crate::ramdisk;
use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::Path;

/// Belongs to a second copy of the system, for updates. Android never uses it here.
const PARTITION: &str = "boot_b";
const MOUNT_POINT: &str = "/mnt/vendor/translator";
const FSTAB: &str = "first_stage_ramdisk/system/etc/fstab.";

/// What a phone without a SIM card has. The image declares these together with its modem, which we
/// leave out. Without them, Android gives apps no telephony service at all, and many do not expect
/// that.
const PHONE_FEATURES: [&str; 7] = [
    "android.hardware.telephony",
    "android.hardware.telephony.gsm",
    "android.hardware.telephony.radio.access",
    "android.hardware.telephony.subscription",
    "android.hardware.telephony.calling",
    "android.hardware.telephony.data",
    "android.hardware.telephony.messaging",
];

/// Declared by the image apart from its hardware package. Android would try to use it.
const MISSING_FEATURE: &str = "android.hardware.uwb";

/// Puts our files, and those in the directory `extra`, on the disk. Returns the path and content of
/// a file that has to replace the one in `vendor_ramdisk`.
pub fn install(
    extra: Option<&Path>,
    disk: &Path,
    vendor_ramdisk: &[u8],
    fstab_suffix: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let mut files = match extra {
        Some(dir) => read_dir(dir, "").map_err(|e| format!("cannot read {}: {e}", dir.display()))?,
        None => empty_dir(""),
    };
    add_file(&mut files, "/etc/permissions/aethervm.xml", features());
    disk_image::write_partition(disk, PARTITION, &erofs::build(&files))?;

    let fstab_path = format!("{FSTAB}{fstab_suffix}");
    let fstab = ramdisk::read_file(vendor_ramdisk, &fstab_path)
        .ok_or_else(|| format!("vendor_boot.img has no {fstab_path}"))?;
    let mut fstab = String::from_utf8(fstab)?;
    fstab += &format!(
        "\n/dev/block/by-name/{PARTITION} {MOUNT_POINT} erofs ro wait,first_stage_mount,nofail\n"
    );
    let Node::Dir { entries, .. } = &files else { unreachable!() };
    for name in entries.keys() {
        fstab += &format!(
            "overlay /system/{name} overlay ro,lowerdir={MOUNT_POINT}/{name}:/system/{name} \
             first_stage_mount,nofail\n"
        );
    }
    Ok((fstab_path, fstab))
}

/// Tells Android, and through it all apps, what this phone has.
fn features() -> String {
    let lines = PHONE_FEATURES.map(|name| format!("    <feature name=\"{name}\" />\n"));
    let missing = format!("    <unavailable-feature name=\"{MISSING_FEATURE}\" />\n");
    format!("<permissions>\n{}{missing}</permissions>\n", lines.concat())
}

fn empty_dir(path: &str) -> Node {
    Node::Dir { entries: BTreeMap::new(), label: label(path) }
}

/// Adds a file with its directories. The path starts below `/system`.
fn add_file(root: &mut Node, path: &str, text: String) {
    let mut node = root;
    for (at, _) in path.match_indices('/').skip(1) {
        let Node::Dir { entries, .. } = node else { return };
        let name = path[..at].rsplit('/').next().unwrap();
        node = entries.entry(name.into()).or_insert_with(|| empty_dir(&path[..at]));
    }
    if let (Node::Dir { entries, .. }, Some((_, name))) = (node, path.rsplit_once('/')) {
        let file = Node::File { data: text.into_bytes(), mode: 0o644, label: label(path) };
        entries.insert(name.into(), file);
    }
}

/// Reads a directory whose path below `/system` is `path`.
fn read_dir(dir: &Path, path: &str) -> std::io::Result<Node> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let inner = format!("{path}/{name}");
        let node = if entry.file_type()?.is_dir() {
            read_dir(&entry.path(), &inner)?
        } else {
            let mode = if inner.starts_with("/bin/") { 0o755 } else { 0o644 };
            Node::File { data: fs::read(entry.path())?, mode, label: label(&inner) }
        };
        entries.insert(name, node);
    }
    Ok(Node::Dir { entries, label: label(path) })
}

/// The security label Android's own rules give to a path below `/system`.
fn label(path: &str) -> &'static str {
    if path.starts_with("/lib64") {
        "u:object_r:system_lib_file:s0"
    } else if path == "/bin/arm64/linker64" {
        "u:object_r:system_linker_exec:s0"
    } else {
        "u:object_r:system_file:s0"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_join_existing_directories() {
        let mut root = empty_dir("");
        add_file(&mut root, "/etc/config.txt", "one".into());
        add_file(&mut root, "/etc/permissions/a.xml", features());
        let dir = |node: &Node, name: &str| match node {
            Node::Dir { entries, .. } => entries.keys().any(|key| key == name),
            Node::File { .. } => false,
        };
        let Node::Dir { entries, .. } = &root else { panic!() };
        assert_eq!(entries.len(), 1);
        assert!(dir(&entries["etc"], "config.txt") && dir(&entries["etc"], "permissions"));
        let Node::Dir { entries, .. } = &entries["etc"] else { panic!() };
        let Node::Dir { entries, .. } = &entries["permissions"] else { panic!() };
        let Node::File { data, .. } = &entries["a.xml"] else { panic!() };
        let text = String::from_utf8_lossy(data);
        assert!(text.contains("<feature name=\"android.hardware.telephony\" />"));
    }
}
