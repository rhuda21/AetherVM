mod adb;
mod android;
mod apk;
mod avb;
mod cuttlefish;
mod disk_image;
mod erofs;
mod gpu;
mod gpu_view;
mod inflate;
mod installer;
mod ramdisk;
mod rotation;
mod sensors;
mod translator;
mod window;
mod zip;

use aethervm_core::VirtualMachine;
use aethervm_core::boot::{load_linux_bzimage, with_shell_init};
use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

const MB: usize = 1024 * 1024;

const USAGE: &str = "Usage:
  aethervm-player [--cpus <n>] <vmlinuz> [initramfs] [disk.img ...]
  aethervm-player [--cpus <n>] [--no-gpu] --android <system-image-dir> [data-dir]

  --cpus sets how many CPU cores the guest gets. The default is half of the host's threads,
  but no more than 4.

  A Cuttlefish image draws on the host's GPU if the Android SDK's emulator is installed.
  --no-gpu makes it draw on the CPU.

  --android boots a Cuttlefish x86_64 image or an Android SDK x86_64 system image.
  Its files are never modified; user data lives in data-dir. That defaults to 'data' beside
  a Cuttlefish image and to images/android for an SDK image.

  Drop APK files on a Cuttlefish image's window to install them.";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (cpu_count, args) = match args[..] {
        ["--cpus", count, ref rest @ ..] => {
            let valid = count.parse().ok().filter(|n| (1..=VirtualMachine::MAX_CPUS).contains(n));
            let max = VirtualMachine::MAX_CPUS;
            (valid.ok_or_else(|| format!("--cpus needs a number from 1 to {max}"))?, rest)
        }
        ref rest => (default_cpu_count(), rest),
    };
    let (use_gpu, args) = match *args {
        ["--no-gpu", ref rest @ ..] => (false, rest),
        ref rest => (true, rest),
    };
    match *args {
        ["--android", image_dir] => boot_android(Path::new(image_dir), None, cpu_count, use_gpu),
        ["--android", image_dir, data_dir] => {
            boot_android(Path::new(image_dir), Some(data_dir.into()), cpu_count, use_gpu)
        }
        [kernel, ref rest @ ..] if !kernel.starts_with('-') => boot_linux(kernel, rest, cpu_count),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(1);
        }
    }
}

/// Leaves the host enough CPU time to stay responsive.
fn default_cpu_count() -> u32 {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    (threads / 2).clamp(1, 4) as u32
}

fn boot_android(
    image_dir: &Path,
    data_dir: Option<PathBuf>,
    cpu_count: u32,
    use_gpu: bool,
) -> Result<(), Box<dyn Error>> {
    if cuttlefish::is_image_dir(image_dir) {
        let data_dir = data_dir.unwrap_or_else(|| image_dir.with_file_name("data"));
        cuttlefish::boot(image_dir, &data_dir, cpu_count, use_gpu)
    } else {
        let data_dir = data_dir.unwrap_or_else(|| "images/android".into());
        android::boot(image_dir, &data_dir, cpu_count)
    }
}

fn boot_linux(kernel: &str, rest: &[&str], cpu_count: u32) -> Result<(), Box<dyn Error>> {
    let kernel = fs::read(kernel)?;
    let initrd = match rest.first() {
        Some(path) => Some(with_shell_init(&fs::read(path)?)),
        None => None,
    };
    let mut vm = VirtualMachine::new(512 * MB, cpu_count)?;
    for disk in rest.iter().skip(1) {
        attach_disk(&mut vm, Path::new(disk), false)?;
    }
    vm.attach_network_card(true)?;
    run(vm, &kernel, initrd.as_deref(), "")
}

fn attach_disk(vm: &mut VirtualMachine, path: &Path, read_only: bool) -> Result<(), String> {
    vm.attach_disk(path, read_only)
        .map_err(|e| format!("cannot open disk {}: {e}", path.display()))
}

fn run(
    mut vm: VirtualMachine,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
) -> Result<(), Box<dyn Error>> {
    let boot_cfg = load_linux_bzimage(&vm.memory, kernel, initrd, cmdline)?;
    vm.init_long_mode(boot_cfg.entry_rip, 0x80000, boot_cfg.boot_params_rsi)?;
    vm.boot()?;
    Ok(())
}
