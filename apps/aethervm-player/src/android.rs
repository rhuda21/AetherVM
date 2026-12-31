//! Boots an Android SDK ("ranchu") x86_64 system image.

use crate::disk_image::create_blank;
use aethervm_core::VirtualMachine;
use aethervm_core::boot::with_bootconfig;
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

const RAM_SIZE: usize = 2048 * crate::MB;
const CACHE_SIZE: u64 = 64 * crate::MB as u64;
const USERDATA_SIZE: u64 = 8 * 1024 * crate::MB as u64;

pub fn boot(image_dir: &Path, data_dir: &Path, cpu_count: u32) -> Result<(), Box<dyn Error>> {
    let read = |name: &str| {
        let path = image_dir.join(name);
        fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))
    };
    let kernel = read("kernel-ranchu")?;
    let ramdisk = read("ramdisk.img")?;
    let vbmeta_params = String::from_utf8(read("VerifiedBootParams.textproto")?)?;
    let initrd = with_bootconfig(&ramdisk, &bootconfig(&vbmeta_params));

    fs::create_dir_all(data_dir)?;
    let cache = data_dir.join("cache.img");
    let userdata = data_dir.join("userdata.img");
    let metadata = data_dir.join("metadata.img");
    if !cache.exists() {
        create_ext4(image_dir, &cache, CACHE_SIZE)?;
    }
    if !userdata.exists() {
        create_ext4(image_dir, &userdata, USERDATA_SIZE)?;
    }
    if !metadata.exists() {
        fs::copy(image_dir.join("encryptionkey.img"), &metadata)?;
    }

    // The image's fstab hardcodes this order: userdata is /dev/block/vdc, metadata is 00:06.0.
    let mut vm = VirtualMachine::new(RAM_SIZE, cpu_count)?;
    crate::attach_disk(&mut vm, &image_dir.join("system.img"), true)?;
    crate::attach_disk(&mut vm, &cache, false)?;
    crate::attach_disk(&mut vm, &userdata, false)?;
    crate::attach_disk(&mut vm, &metadata, false)?;

    // The image's logcat service writes to the second virtio console, /dev/hvc1. SELinux only
    // lets it start on userdebug images; on "user" ones (Google Play) the file stays empty.
    let logcat = data_dir.join("logcat.txt");
    vm.attach_console(Box::new(std::io::sink()));
    vm.attach_console(Box::new(File::create(&logcat)?));
    println!("[AetherVM] Android log (userdebug images only): {}", logcat.display());

    // devkmsg=on lifts the rate limit that would otherwise drop most of init's log.
    crate::run(&mut vm, &kernel, Some(&initrd), "printk.devkmsg=on").map(drop)
}

/// `androidboot.*` properties, plus the verified-boot digest that ships with the image.
fn bootconfig(vbmeta_params: &str) -> String {
    let mut config = String::from(
        r#"androidboot.boot_devices="pci0000:00/0000:00:03.0 pci0000:00/0000:00:06.0"
androidboot.hardware="ranchu"
androidboot.qemu="1"
androidboot.serialno="AETHERVM0"
androidboot.veritymode="enforcing"
"#,
    );
    // Lines look like: param: "androidboot.vbmeta.size=6784"
    for line in vbmeta_params.lines() {
        let param = line.trim().strip_prefix("param:").map(|p| p.trim().trim_matches('"'));
        if let Some((key, value)) = param.and_then(|p| p.split_once('=')) {
            config.push_str(&format!("{key}=\"{value}\"\n"));
        }
    }
    config
}

/// Creates a sparse ext4 image using the SDK's own mke2fs. Nothing is left behind on failure.
fn create_ext4(image_dir: &Path, path: &Path, size: u64) -> Result<(), Box<dyn Error>> {
    let mke2fs = find_mke2fs(image_dir)
        .ok_or("mke2fs.exe not found: install the Android SDK Platform-Tools")?;
    println!("[AetherVM] Creating {} ({} MB)", path.display(), size / crate::MB as u64);

    let partial = path.with_extension("partial");
    drop(create_blank(&partial, size)?);

    let output = Command::new(&mke2fs)
        .env("MKE2FS_CONFIG", mke2fs.with_file_name("mke2fs.conf"))
        .args(["-q", "-F", "-t", "ext4", "-b", "4096"])
        .arg(&partial)
        .output()?;
    if !output.status.success() {
        let _ = fs::remove_file(&partial);
        return Err(format!("mke2fs failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    fs::rename(&partial, path)?;
    Ok(())
}

/// Looks for `platform-tools/mke2fs.exe` in the SDK that contains the system image.
fn find_mke2fs(image_dir: &Path) -> Option<PathBuf> {
    let image_dir = image_dir.canonicalize().ok()?;
    image_dir
        .ancestors()
        .map(|dir| dir.join("platform-tools").join("mke2fs.exe"))
        .find(|path| path.exists())
}
