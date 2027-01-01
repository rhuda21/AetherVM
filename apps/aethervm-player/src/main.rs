mod adb;
mod android;
mod android_log;
mod after_start;
mod androids;
mod apk;
mod avb;
mod clipboard;
mod controls;
mod copy_card;
mod cover;
mod crash;
mod cuttlefish;
mod dialog;
mod disk_image;
mod erofs;
mod ext4;
mod file_dialog;
mod fluent;
mod gamepad;
mod gpu;
mod gpu_view;
mod inflate;
mod iso9660;
mod identity;
mod installer;
mod key_editor;
mod key_grabber;
mod key_map;
mod linux_boot;
mod linux_folder;
mod machine_bar;
mod machine_manager;
mod machine_screen;
mod machine_settings;
mod machines;
mod manager;
mod name_box;
mod phone;
mod places;
mod pointer;
mod ramdisk;
mod rotation;
mod screenshot;
mod secure_boot;
mod sensors;
mod settings;
mod settings_window;
mod sharing;
mod snapshots;
mod toolbar;
mod tools_disc;
mod system_files;
mod translator;
mod volume;
mod updates;
mod usb_menu;
mod window;
mod zip;

use aethervm_core::{Exit, VirtualMachine};
use aethervm_core::boot::{load_linux_bzimage, with_shell_init};
use cuttlefish::Options;
use settings::Settings;
use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;

const MB: usize = 1024 * 1024;

/// Where Android is, relative to the project's directory.
const IMAGE_DIR: &str = "images/cuttlefish/image";

const USAGE: &str = "Usage:
  aethervm-player
  aethervm-player --manager
  aethervm-player --machines
  aethervm-player [--cpus <n>] <vmlinuz> [initramfs] [disk.img ...]
  aethervm-player [--cpus <n>] [--no-gpu] --android <system-image-dir> [data-dir]

  Without anything else it starts the Cuttlefish image in images/cuttlefish/image, as the
  toolbar's settings say. If there are several Androids, it shows the list of them, as
  --manager always does. The options below win over the settings.

  --machines shows the virtual machines that run Linux or Windows.

  --cpus sets how many CPU cores the guest gets. The default is half of the host's threads,
  but no more than 4.

  A Cuttlefish image draws on the host's GPU if the Android SDK's emulator is installed.
  --no-gpu makes it draw on the CPU.

  --android boots a Cuttlefish x86_64 image or an Android SDK x86_64 system image.
  Its files are never modified; user data lives in data-dir. That defaults to 'data' beside
  a Cuttlefish image and to images/android for an SDK image.

  Drop APK files on a Cuttlefish image's window to install them. Other files are copied to
  Android's Downloads folder.";

fn main() {
    // Returning from here would be the end that `leave` avoids, as most of this shows windows.
    match run_as_told() {
        Ok(()) => crash::leave(),
        Err(e) => {
            eprintln!("Error: {e}");
            crash::leave_with(1)
        }
    }
}

/// Does what the command line says.
fn run_as_told() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let started = match args[..] {
        [] => Some(find_image().inspect(|_| updates::look_sometimes()).and_then(|image_dir| {
            if androids::list(&image_dir).len() > 1 {
                return Ok(manager::run(&image_dir)?);
            }
            boot_android(&image_dir, None, Options::default())
        })),
        ["--manager"] => {
            updates::look_sometimes();
            Some(find_image().and_then(|dir| Ok(manager::run(&dir)?)))
        }
        ["--machines"] => {
            updates::look_sometimes();
            return Ok(machine_manager::run().inspect_err(|e| {
                show_error(&format!("The virtual machines cannot be shown.\n\n{e}"));
            })?);
        }
        // Its window starts them like this.
        ["--machine", folder] => {
            let result = machines::run(Path::new(folder));
            return result.inspect_err(|e| {
                show_error(&format!("The virtual machine cannot run.\n\n{e}"));
            });
        }
        ["--update", reason] => {
            updates::run(reason == "asked");
            return Ok(());
        }
        // The installer starts it like this after an update.
        ["--updated"] => {
            updates::tell_done(find_image().is_ok());
            return Ok(());
        }
        ["--helper", process, guest, folder] => {
            crash::help(process, guest, Path::new(folder));
            return Ok(());
        }
        // The manager starts Androids like this.
        ["--open", data_dir] => Some(find_image().and_then(|image_dir| {
            boot_android(&image_dir, Some(data_dir.into()), Options::default())
        })),
        _ => None,
    };
    if let Some(result) = started {
        return result.inspect_err(|e| show_error(&format!("Android cannot start.\n\n{e}")));
    }
    let (cores, args) = match args[..] {
        ["--cpus", count, ref rest @ ..] => {
            let valid = count.parse().ok().filter(|n| (1..=VirtualMachine::MAX_CPUS).contains(n));
            let max = VirtualMachine::MAX_CPUS;
            let cores = valid.ok_or_else(|| format!("--cpus needs a number from 1 to {max}"))?;
            (Some(cores), rest)
        }
        ref rest => (None, rest),
    };
    let (no_gpu, args) = match *args {
        ["--no-gpu", ref rest @ ..] => (true, rest),
        ref rest => (false, rest),
    };
    let options = Options { cores, no_gpu };
    match *args {
        ["--android", image_dir] => boot_android(Path::new(image_dir), None, options),
        ["--android", image_dir, data_dir] => {
            boot_android(Path::new(image_dir), Some(data_dir.into()), options)
        }
        [kernel, ref rest @ ..] if !kernel.starts_with('-') => {
            boot_linux(kernel, rest, cores.unwrap_or(Settings::default().cores))
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(1);
        }
    }
}

/// Finds the Android image of the project the program or the current directory is in.
fn find_image() -> Result<PathBuf, Box<dyn Error>> {
    let places = [env::current_exe(), env::current_dir()];
    let image_dir = places
        .iter()
        .flatten()
        .flat_map(|place| place.ancestors())
        .map(|dir| dir.join(IMAGE_DIR))
        .find(|dir| cuttlefish::is_image_dir(dir))
        .ok_or_else(|| format!("There is no Android image in {IMAGE_DIR}."))?;
    Ok(image_dir)
}

/// There may be no console to print errors to.
fn show_error(message: &str) {
    dialog::show_error(HWND::default(), message);
}

fn boot_android(
    image_dir: &Path,
    data_dir: Option<PathBuf>,
    options: Options,
) -> Result<(), Box<dyn Error>> {
    if cuttlefish::is_image_dir(image_dir) {
        let data_dir = data_dir.unwrap_or_else(|| androids::main_folder(image_dir));
        cuttlefish::boot(image_dir, &data_dir, options)
    } else {
        let data_dir = data_dir.unwrap_or_else(|| "images/android".into());
        android::boot(image_dir, &data_dir, options.cores.unwrap_or(Settings::default().cores))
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
    run(&mut vm, &kernel, initrd.as_deref(), "").map(drop)
}

fn attach_disk(vm: &mut VirtualMachine, path: &Path, read_only: bool) -> Result<(), String> {
    vm.attach_disk(path, read_only)
        .map_err(|e| format!("cannot open disk {}: {e}", path.display()))
}

fn run(
    vm: &mut VirtualMachine,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
) -> Result<Exit, Box<dyn Error>> {
    let boot_cfg = load_linux_bzimage(&vm.memory, kernel, initrd, cmdline)?;
    vm.init_long_mode(boot_cfg.entry_rip, 0x80000, boot_cfg.boot_params_rsi)?;
    Ok(vm.boot()?)
}
