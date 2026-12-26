//! Adds a translator for ARM apps to Android while it boots, without changing the image.
//!
//! The translator's files go on a spare partition. The ramdisk tells Android's `init` to lay them
//! over the system's own directories, and to announce the translator to the rest of Android.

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
const LIBRARY: &str = "libberberis_arm64.so";
const FSTAB: &str = "first_stage_ramdisk/system/etc/fstab.";

/// Whether there is a translator in `dir`, laid out like the `/system` of Android.
pub fn is_installed(dir: &Path) -> bool {
    dir.join("system/lib64").join(LIBRARY).exists()
}

/// Puts the translator in `dir` on the disk, and returns a ramdisk to follow `vendor_ramdisk`.
pub fn install(
    dir: &Path,
    disk: &Path,
    vendor_ramdisk: &[u8],
    fstab_suffix: &str,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let system = dir.join("system");
    let files = read_dir(&system, "")
        .map_err(|e| format!("cannot read the ARM translator in {}: {e}", system.display()))?;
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
    let properties = format!(
        "ro.dalvik.vm.native.bridge={LIBRARY}\n\
         ro.dalvik.vm.isa.arm64=x86_64\n"
    );
    Ok(ramdisk::build(&[
        (&fstab_path, fstab.as_bytes()),
        // Meant for debugging, these make Android load properties that override the image's.
        ("force_debuggable", b""),
        ("adb_debug.prop", properties.as_bytes()),
    ]))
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
