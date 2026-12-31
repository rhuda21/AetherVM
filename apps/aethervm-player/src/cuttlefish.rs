//! Boots a Cuttlefish x86_64 image, Google's Android build for virtual machines.
//!
//! This stands in for both the bootloader and Google's `cvd` launcher, which normally supply the
//! merged ramdisk, the partitioned disk and the `androidboot.*` settings below.

use crate::android_log::{Event, LogWatcher};
use crate::after_start;
use crate::androids;
use crate::avb::{self, VbmetaDigest};
use crate::clipboard;
use crate::controls;
use crate::crash::{self, Guest};
use crate::disk_image::{self, Partition};
use crate::gamepad;
use crate::gpu;
use crate::installer;
use crate::ramdisk;
use crate::sensors;
use crate::settings::{self, Settings};
use crate::system_files;
use crate::translator;
use crate::window::Window;
use aethervm_core::{Exit, VirtualMachine};
use aethervm_core::boot::with_bootconfig;
use aethervm_core::devices::virtio_gpu::Display;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, mpsc};

const MB: u64 = crate::MB as u64;
/// Which of the image's disk layouts to use.
const FSTAB_SUFFIX: &str = "cf.ext4.cts";
const VBMETA_SIZE: u64 = 64 * 1024;
const METADATA_SIZE: u64 = 64 * MB;
const USERDATA_SIZE: u64 = 8 * 1024 * MB;

/// The image addresses its virtio consoles by number, so all of them have to exist.
const CONSOLE_COUNT: usize = 20;
const LOGCAT_CONSOLE: usize = 2;
const SENSORS_CONTROL_CONSOLE: usize = 18;
const SENSORS_DATA_CONSOLE: usize = 19;

/// Whether each network card is connected. The image reserves the first for mobile data and waits
/// for it while booting. Ordinary apps may not use the second. The third was meant to carry Wi-Fi,
/// but the image's security policy forbids that, so Android treats it as Ethernet.
const NETWORK_CARDS: [bool; 3] = [false, false, true];

/// What the command line can choose.
#[derive(Clone, Copy, Default)]
pub struct Options {
    pub cores: Option<u32>,
    pub no_gpu: bool,
}

pub fn is_image_dir(dir: &Path) -> bool {
    dir.join("super.img").exists() && dir.join("vendor_boot.img").exists()
}

/// Boots with the settings stored in `data_dir`. The options from the command line win over them.
pub fn boot(image_dir: &Path, data_dir: &Path, options: Options) -> Result<(), Box<dyn Error>> {
    let read = |name: &str| {
        let path = image_dir.join(name);
        fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))
    };
    let boot_image = read("boot.img")?;
    let kernel = parse_boot_image(&boot_image).ok_or("boot.img is not a v4 boot image")?.0;
    let init_boot = read("init_boot.img")?;
    let android_ramdisk = parse_boot_image(&init_boot).ok_or("init_boot.img is not a v4 boot image")?.1;
    let vendor_boot = read("vendor_boot.img")?;
    let vendor =
        VendorBoot::parse(&vendor_boot).ok_or("vendor_boot.img is not a v4 vendor boot image")?;

    fs::create_dir_all(data_dir)?;
    let _lock = lock(data_dir)?;
    crash::start_helper(Guest::Android, data_dir);
    let settings_file = data_dir.join(settings::FILE_NAME);
    let mut settings = Settings::load(&settings_file);
    settings.cores = options.cores.unwrap_or(settings.cores);
    settings.use_gpu &= !options.no_gpu;
    let disk = data_dir.join(androids::DISK);
    if !disk.exists() {
        println!("[AetherVM] Creating {} (first boot only)", disk.display());
        disk_image::build_gpt_disk(&disk, &partitions(image_dir))?;
    }
    let mut ramdisks = vec![vendor.ramdisk, android_ramdisk];
    let translator = image_dir.with_file_name("translator");
    let runs_arm = translator::is_installed(&translator);
    let translator_files = translator.join("system");
    let extra = runs_arm.then_some(&*translator_files);
    let mut files = vec![system_files::install(extra, &disk, vendor.ramdisk, FSTAB_SUFFIX)?];
    let mut properties = String::new();
    if runs_arm {
        properties += &translator::properties();
    } else {
        println!("[AetherVM] No ARM translator in {}", translator.display());
    }
    if let Some(phone) = settings.phone {
        println!("[AetherVM] Android reports itself as a {}", phone.name);
        properties += &phone.properties();
    }
    if !properties.is_empty() {
        // Meant for debugging, these make Android load properties that override the image's.
        files.push(("force_debuggable".into(), String::new()));
        files.push(("adb_debug.prop".into(), properties));
    }
    let files: Vec<_> = files.iter().map(|(name, data)| (&name[..], data.as_bytes())).collect();
    let extra = ramdisk::build(&files);
    ramdisks.push(&extra);
    let logcat = data_dir.join("logcat.txt");
    println!("[AetherVM] Android log: {}", logcat.display());

    let mut vm = VirtualMachine::new(settings.memory_gb as usize * 1024 * crate::MB, settings.cores)?;
    crate::attach_disk(&mut vm, &disk, false)?;
    let (width, height) = settings.screen;
    let window = Window::open(width, height, settings_file.clone())?;
    let touchscreen = vm.attach_touchscreen(width, height);
    let (keyboard, mouse) = vm.attach_keyboard_with_pointer();
    window.connect_input(touchscreen, keyboard, mouse, settings.density());
    let [install_notices, control_notices] = [window.notices(), window.notices()];
    let (dropped, files) = mpsc::channel();
    window.connect_files(dropped);
    let (asked, actions) = mpsc::channel();
    window.connect_actions(asked);
    window.connect_pauser(vm.pauser());
    let (visited, visits) = mpsc::channel();
    window.connect_visits(visited);
    let handle = window.handle();
    gamepad::start(handle);
    let follower = window.follower();
    let accelerated = attach_display(&mut vm, window, settings.use_gpu);
    vm.attach_rng();
    let (sensor_output, sensor_requests) = sensors::requests();
    let mut sensor_output = Some(sensor_output);
    let log = LogWatcher::new(File::create(&logcat)?, move |event| match event {
        Event::Turned(rotation) => follower.turn(rotation),
        Event::App(name) => follower.switch_app(name),
    });
    let mut log = Some(log);
    let mut inputs = Vec::new();
    for console in 0..CONSOLE_COUNT {
        let output: Box<dyn Write + Send> = match console {
            LOGCAT_CONSOLE => Box::new(log.take().unwrap()),
            SENSORS_CONTROL_CONSOLE => Box::new(sensor_output.take().unwrap()),
            _ => Box::new(io::sink()),
        };
        inputs.push(vm.attach_console(output));
    }
    let mut network = None;
    for connected in NETWORK_CARDS {
        network = vm.attach_network_card(connected)?.or(network);
    }
    if let Some(network) = network {
        let network = Arc::new(network);
        if let Some(port) = std::env::var("AETHER_ADB").ok().and_then(|p| p.parse::<u16>().ok()) {
            let network = Arc::clone(&network);
            std::thread::spawn(move || {
                let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
                for host in listener.incoming().flatten() {
                    let Ok(guest) = network.connect(crate::adb::PORT) else { continue };
                    let pump = |mut a: std::net::TcpStream, mut b: std::net::TcpStream| {
                        std::thread::spawn(move || {
                            _ = io::copy(&mut a, &mut b);
                            _ = b.shutdown(std::net::Shutdown::Both);
                        });
                    };
                    pump(host.try_clone().unwrap(), guest.try_clone().unwrap());
                    pump(guest, host);
                }
            });
        }
        let sent = data_dir.join("sent files.txt");
        installer::start(
            files,
            Arc::clone(&network),
            install_notices,
            sent.clone(),
            runs_arm,
        );
        after_start::set_up(settings.phone, Arc::clone(&network));
        clipboard::start(visits, Arc::clone(&network), handle, settings_file.clone());
        controls::start(actions, network, control_notices, settings_file, sent);
    }
    vm.attach_sound_card()?;
    let sensor_data = inputs.swap_remove(SENSORS_DATA_CONSOLE);
    let sensor_control = inputs.swap_remove(SENSORS_CONTROL_CONSOLE);
    sensors::serve(sensor_requests, sensor_control, sensor_data);

    // Each ramdisk unpacks over the ones before.
    let vbmeta = avb::vbmeta_digest(image_dir)?;
    let config = bootconfig(vendor.bootconfig, &vbmeta, &settings, accelerated);
    let initrd = with_bootconfig(&ramdisks.concat(), &config);
    vm.on_trouble(crash::teller(Guest::Android, data_dir, handle));
    let exit = crate::run(&mut vm, kernel, Some(&initrd), vendor.cmdline)?;
    crash::wait_for_answer();
    if exit == Exit::Failed {
        crash::end(Guest::Android, data_dir, handle, vm.failure().map(String::from));
    }
    controls::leave()
}

/// Makes sure that no other instance uses the same data for as long as the file stays open. Two of
/// them would destroy Android's disk.
fn lock(data_dir: &Path) -> Result<File, String> {
    androids::lock_soon(data_dir).map_err(|_| {
        format!("Android is already running, or {} cannot be written.", data_dir.display())
    })
}

/// Attaches the window as the screen. Returns whether the host's GPU draws its contents.
fn attach_display(vm: &mut VirtualMachine, window: Window, use_gpu: bool) -> bool {
    let draw_on_cpu = |vm: &mut VirtualMachine, display: Box<dyn Display>| {
        vm.attach_display(Box::new(SwappedColors { display, pixels: Vec::new() }))
            .expect("cannot attach the screen");
    };
    if !use_gpu {
        draw_on_cpu(vm, Box::new(window));
        return false;
    }
    let Some(renderer) = gpu::find_renderer() else {
        println!("[AetherVM] Drawing on the CPU: no Android SDK with the emulator was found.");
        println!("[AetherVM] Set ANDROID_HOME to the SDK's directory to use the GPU.");
        draw_on_cpu(vm, Box::new(window));
        return false;
    };
    match vm.attach_accelerated_display(Box::new(window), &renderer) {
        Ok(()) => {
            println!("[AetherVM] Drawing on the GPU with {}", renderer.display());
            true
        }
        Err((window, e)) => {
            println!("[AetherVM] Drawing on the CPU: cannot use {}: {e}", renderer.display());
            draw_on_cpu(vm, window);
            false
        }
    }
}

/// Swaps red and blue. Without a GPU, Android draws red into the first byte of each pixel, whatever
/// it is told, but Linux says that this byte is blue.
struct SwappedColors {
    display: Box<dyn Display>,
    pixels: Vec<u8>,
}

impl Display for SwappedColors {
    fn size(&self) -> (u32, u32) {
        self.display.size()
    }

    fn present(&mut self, width: u32, height: u32, pixels: &[u8]) {
        self.pixels.clear();
        let (pixels, _) = pixels.as_chunks::<4>();
        self.pixels.extend(pixels.iter().flat_map(|&[red, green, blue, x]| [blue, green, red, x]));
        self.display.present(width, height, &self.pixels);
    }
}

/// The disk layout the image's fstab expects. Blank partitions are formatted by Android.
fn partitions(image_dir: &Path) -> Vec<Partition> {
    let blank = |name: &str, size| Partition { name: name.into(), image: None, size };
    let mut parts = vec![blank("misc", MB), blank("frp", MB)];
    for (name, size) in [
        ("boot", 0),
        ("init_boot", 0),
        ("vendor_boot", 0),
        ("vbmeta", VBMETA_SIZE),
        ("vbmeta_system", VBMETA_SIZE),
        ("vbmeta_vendor_dlkm", VBMETA_SIZE),
        ("vbmeta_system_dlkm", VBMETA_SIZE),
    ] {
        for slot in ["a", "b"] {
            parts.push(Partition {
                name: format!("{name}_{slot}"),
                image: Some(image_dir.join(format!("{name}.img"))),
                size,
            });
        }
    }
    parts.push(Partition {
        name: "super".into(),
        image: Some(image_dir.join("super.img")),
        size: 0,
    });
    parts.push(blank("metadata", METADATA_SIZE));
    parts.push(blank("userdata", USERDATA_SIZE));
    parts
}

fn bootconfig(
    vendor: &str,
    vbmeta: &VbmetaDigest,
    device: &Settings,
    accelerated: bool,
) -> String {
    let mut config = format!("{}\n", vendor.trim_end_matches(['\0', '\n']));
    let vbmeta_size = vbmeta.size.to_string();
    let memory = format!("{}MB", device.memory_gb * 1024);
    let density = device.density().to_string();
    let settings = [
        // Bootloader
        ("boot_devices", "pci0000:00/0000:00:03.0"),
        ("slot_suffix", "_a"),
        ("force_normal_boot", "1"),
        ("verifiedbootstate", "orange"),
        ("veritymode", "enforcing"),
        ("vbmeta.device_state", "unlocked"),
        ("vbmeta.hash_alg", "sha256"),
        ("vbmeta.size", &vbmeta_size),
        ("vbmeta.digest", &vbmeta.sha256),
        // Device
        ("serialno", "AETHERVM0"),
        ("serialconsole", "0"),
        ("ddr_size", &memory),
        ("lcd_density", &density),
        ("fstab_suffix", FSTAB_SUFFIX),
        ("setupwizard_mode", "DISABLED"),
        ("enable_bootanimation", "1"),
        ("enable_confirmationui", "0"),
        ("hw_timeout_multiplier", "3"),
        ("openthread_node_id", "1"),
        // Without a port the light service crashes, and the system waits for it forever.
        ("vsock_lights_port", "6900"),
        ("vsock_lights_cid", "3"),
        ("wifi_mac_prefix", "5554"),
        ("wifi_impl", "virt_wifi"),
        ("hypervisor.version", "aethervm"),
        ("hypervisor.vm.supported", "0"),
        ("hypervisor.protected_vm.supported", "0"),
        ("audio.tinyalsa.ignore_output", "false"),
        ("audio.tinyalsa.simulate_input", "true"),
        ("cuttlefish_service_bluetooth_checker", "false"),
        // Graphics
        ("hardware.gralloc", "minigbm"),
        ("hardware.hwcomposer", "ranchu"),
        ("hardware.hwcomposer.display_finder_mode", "drm"),
        ("hardware.hwcomposer.display_framebuffer_format", "rgba"),
        ("hardware.egl", "angle"),
        ("opengles.version", "196609"), // OpenGL ES 3.1
        ("vendor.apex.com.google.cf.vulkan", "com.google.cf.vulkan.pastel"),
        (
            "vendor.apex.com.android.hardware.graphics.composer",
            "com.android.hardware.graphics.composer.ranchu",
        ),
        // There is no modem. Android would wait for it forever.
        ("vendor.apex.com.google.cf.rild", "none"),
        // Nor radios for smart homes (Thread) and for measuring distances (ultra-wideband).
        ("vendor.apex.com.android.hardware.threadnetwork", "none"),
        ("vendor.apex.com.android.hardware.uwb", "none"),
        // Security services that run inside the guest instead of on the host
        ("vendor.apex.com.android.hardware.keymint", "com.android.hardware.keymint.rust_nonsecure"),
        ("vendor.apex.com.android.hardware.gatekeeper", "com.android.hardware.gatekeeper.nonsecure"),
        ("vendor.apex.com.android.hardware.secure_element", "com.android.hardware.secure_element"),
        ("vendor.apex.com.android.hardware.strongbox", "none"),
        ("vendor.apex.com.android.hardware.weaver", "none"),
        (
            "vendor.apex.com.google.emulated.camera.provider.hal",
            "com.google.emulated.camera.provider.hal",
        ),
    ];
    let vulkan_settings: &[_] = if accelerated {
        &[
            ("cpuvulkan.version", "0"),
            ("hardware.vulkan", "ranchu"),
            ("hardware.gltransport", "virtio-gpu-asg"),
        ]
    } else {
        &[
            ("cpuvulkan.version", "4206592"), // Vulkan 1.3
            ("hardware.vulkan", "pastel"),
        ]
    };
    for (key, value) in settings.iter().chain(vulkan_settings) {
        config.push_str(&format!("androidboot.{key}=\"{value}\"\n"));
    }
    config
}

/// Splits a v4 boot image into its kernel and ramdisk.
fn parse_boot_image(image: &[u8]) -> Option<(&[u8], &[u8])> {
    const PAGE: usize = 4096;
    if !image.starts_with(b"ANDROID!") || le32(image, 40)? != 4 {
        return None;
    }
    let kernel_size = le32(image, 8)?;
    let ramdisk_start = PAGE + kernel_size.next_multiple_of(PAGE);
    Some((
        image.get(PAGE..PAGE + kernel_size)?,
        image.get(ramdisk_start..ramdisk_start + le32(image, 12)?)?,
    ))
}

struct VendorBoot<'a> {
    ramdisk: &'a [u8],
    cmdline: &'a str,
    bootconfig: &'a str,
}

impl<'a> VendorBoot<'a> {
    fn parse(image: &'a [u8]) -> Option<Self> {
        if !image.starts_with(b"VNDRBOOT") || le32(image, 8)? != 4 {
            return None;
        }
        let page = le32(image, 12)?;
        if !page.is_power_of_two() {
            return None;
        }
        let ramdisk_size = le32(image, 24)?;
        let cmdline = std::str::from_utf8(image.get(28..28 + 2048)?).ok()?;
        let ramdisk_start = le32(image, 2096)?.next_multiple_of(page);
        let bootconfig_start = [ramdisk_size, le32(image, 2100)?, le32(image, 2112)?]
            .iter()
            .fold(ramdisk_start, |at, size| at + size.next_multiple_of(page));
        let bootconfig = image.get(bootconfig_start..bootconfig_start + le32(image, 2124)?)?;
        Some(Self {
            ramdisk: image.get(ramdisk_start..ramdisk_start + ramdisk_size)?,
            cmdline: cmdline.trim_end_matches('\0'),
            bootconfig: std::str::from_utf8(bootconfig).ok()?,
        })
    }
}

fn le32(data: &[u8], offset: usize) -> Option<usize> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
}
