use crate::memory::GuestMemory;

const KERNEL_LOAD_ADDR: usize = 0x0100_0000; // 16 MB
const BOOT_PARAMS_ADDR: usize = 0x0001_0000; // 64 KB
const CMDLINE_ADDR: usize = 0x0002_0000;     // 128 KB
const INITRD_LOAD_ADDR: usize = 0x0800_0000; // 128 MB
const GDT_ADDR: usize = 0x0000_1000;         // 4 KB

/// Kernel arguments every guest needs on this machine.
const BASE_CMDLINE: &str =
    "console=ttyS0 8250.nr_uarts=1 reboot=k tsc=reliable";

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct E820Entry {
    addr: u64,
    size: u64,
    entry_type: u32,
}

pub struct BootArtifacts {
    pub entry_rip: u64,
    pub boot_params_rsi: u64,
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Appends an `/init` that drops to a shell to an initramfs.
pub fn with_shell_init(initrd: &[u8]) -> Vec<u8> {
    let mut out = initrd.to_vec();
    out.resize(align4(out.len()), 0);
    out.extend(build_init_cpio_overlay());
    out
}

/// Appends a Linux boot configuration block (`key = "value"` lines) to an initramfs.
pub fn with_bootconfig(initrd: &[u8], config: &str) -> Vec<u8> {
    let mut data = config.as_bytes().to_vec();
    // The trailer must end on a 4-byte boundary; its own length already is a multiple of 4.
    let end = initrd.len() + data.len();
    data.resize(data.len() + align4(end) - end, 0);
    let checksum = data.iter().fold(0u32, |sum, &b| sum.wrapping_add(b as u32));

    let mut out = initrd.to_vec();
    out.extend_from_slice(&data);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(b"#BOOTCONFIG\n");
    out
}

/// Builds an uncompressed SVR4 `newc` CPIO archive containing `/init` (mode 0755)
/// so Linux's initramfs unpacker overlays it onto the existing initrd in RAM.
fn build_init_cpio_overlay() -> Vec<u8> {
    let init_script = [
        "#!/bin/sh",
        "export PATH=/bin:/sbin:/usr/bin:/usr/sbin",
        "/bin/busybox --install -s /bin 2>/dev/null",
        "mount -t proc proc /proc 2>/dev/null",
        "mount -t sysfs sysfs /sys 2>/dev/null",
        "mount -t devtmpfs devtmpfs /dev 2>/dev/null",
        "modprobe virtio_blk 2>/dev/null",
        "mkdir -p /dev/pts /tmp /run",
        "mount -t devpts devpts /dev/pts 2>/dev/null",
        "echo ''",
        "echo '=== Welcome to AetherVM (Alpine Linux 64-bit) ==='",
        "while true; do",
        "    /bin/sh",
        "done",
        "",
    ]
    .join("\n");

    let mut out = Vec::new();

    let push_entry = |buf: &mut Vec<u8>, name: &[u8], mode: u32, data: &[u8]| {
        let namesize = name.len() + 1;
        let header = format!(
            "070701{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}",
            1,          // ino
            mode,       // mode
            0,          // uid
            0,          // gid
            1,          // nlink
            0,          // mtime
            data.len(), // filesize
            0,          // devmajor
            0,          // devminor
            0,          // rdevmajor
            0,          // rdevminor
            namesize,   // namesize
            0           // check
        );
        buf.extend_from_slice(header.as_bytes());
        buf.extend_from_slice(name);
        buf.push(0);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
        buf.extend_from_slice(data);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    };

    push_entry(&mut out, b"init", 0o100755, init_script.as_bytes());
    push_entry(&mut out, b"TRAILER!!!", 0, &[]);
    let pad = align4(out.len()) - out.len();
    out.extend(std::iter::repeat(0u8).take(pad));
    out
}

/// Loads a Linux bzImage + initramfs into guest RAM and populates the x86_64 Zero Page.
/// `extra_cmdline` is appended to the built-in kernel command line.
pub fn load_linux_bzimage(
    mem: &GuestMemory,
    kernel_image: &[u8],
    initrd_image: Option<&[u8]>,
    extra_cmdline: &str,
) -> std::io::Result<BootArtifacts> {
    if kernel_image.len() < 0x260 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Kernel image too small to contain Linux boot header",
        ));
    }

    let magic = u32::from_le_bytes(kernel_image[0x202..0x206].try_into().unwrap());
    if magic != 0x5372_6448 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid Linux boot protocol magic: 0x{:08X}", magic),
        ));
    }

    let mut setup_sects = kernel_image[0x1F1] as usize;
    if setup_sects == 0 {
        setup_sects = 4;
    }
    let payload_offset = (setup_sects + 1) * 512;
    if payload_offset >= kernel_image.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Kernel setup_sects exceeds image size",
        ));
    }

    let setup_header_end = (0x202 + kernel_image[0x201] as usize).min(kernel_image.len());
    mem.write_bytes(
        BOOT_PARAMS_ADDR + 0x1F1,
        &kernel_image[0x1F1..setup_header_end],
    );

    let protected_mode_kernel = &kernel_image[payload_offset..];
    mem.write_bytes(KERNEL_LOAD_ADDR, protected_mode_kernel);
    println!(
        "[AetherVM] Loaded vmlinuz payload ({} bytes) at 0x{:X}",
        protected_mode_kernel.len(),
        KERNEL_LOAD_ADDR
    );

    if let Some(initrd) = initrd_image {
        mem.write_bytes(INITRD_LOAD_ADDR, initrd);
        mem.write_u32(BOOT_PARAMS_ADDR + 0x218, INITRD_LOAD_ADDR as u32);
        mem.write_u32(BOOT_PARAMS_ADDR + 0x21C, initrd.len() as u32);
        let magic_preview: Vec<String> = initrd
            .iter()
            .take(4)
            .map(|b| format!("{:02X}", b))
            .collect();
        println!(
            "[AetherVM] Loaded initrd ({} bytes) at 0x{:X}, magic: {}",
            initrd.len(),
            INITRD_LOAD_ADDR,
            magic_preview.join(" ")
        );
    }

    let cmdline = format!("{BASE_CMDLINE} {extra_cmdline}");
    let cmdline = cmdline.trim_end();
    mem.write_bytes(CMDLINE_ADDR, cmdline.as_bytes());
    mem.write_bytes(CMDLINE_ADDR + cmdline.len(), &[0]);
    mem.write_u32(BOOT_PARAMS_ADDR + 0x228, CMDLINE_ADDR as u32);
    mem.write_u32(BOOT_PARAMS_ADDR + 0x238, cmdline.len() as u32);

    mem.write_bytes(BOOT_PARAMS_ADDR + 0x210, &[0xFF]);
    let mut loadflags = [0u8; 1];
    mem.read_bytes(BOOT_PARAMS_ADDR + 0x211, &mut loadflags);
    loadflags[0] |= 0x01; // LOADED_HIGH
    loadflags[0] &= !0x80; // Clear KEEP_SEGMENTS
    mem.write_bytes(BOOT_PARAMS_ADDR + 0x211, &loadflags);

    let mut e820 = vec![
        E820Entry {
            addr: 0x0000_0000,
            size: 0x0009_FC00,
            entry_type: 1, // Usable RAM
        },
        E820Entry {
            addr: 0x0009_FC00,
            size: 0x0006_0400,
            entry_type: 2, // Reserved BIOS / ACPI ROM area (0x9FC00 - 0xFFFFF)
        },
    ];
    for (start, size) in mem.regions() {
        let addr = start.max(0x0010_0000);
        // Usable Extended RAM
        e820.push(E820Entry { addr, size: start + size - addr, entry_type: 1 });
    }

    mem.write_bytes(BOOT_PARAMS_ADDR + 0x1E8, &[e820.len() as u8]);
    for (i, entry) in e820.iter().enumerate() {
        let offset = BOOT_PARAMS_ADDR + 0x2D0 + i * std::mem::size_of::<E820Entry>();
        let bytes = unsafe {
            std::slice::from_raw_parts(
                entry as *const E820Entry as *const u8,
                std::mem::size_of::<E820Entry>(),
            )
        };
        mem.write_bytes(offset, bytes);
    }

    mem.write_u64(GDT_ADDR, 0x0000_0000_0000_0000);
    mem.write_u64(GDT_ADDR + 8, 0x00AF_9A00_0000_FFFF);
    mem.write_u64(GDT_ADDR + 16, 0x00CF_9200_0000_FFFF);

    Ok(BootArtifacts {
        entry_rip: (KERNEL_LOAD_ADDR as u64) + 0x200,
        boot_params_rsi: BOOT_PARAMS_ADDR as u64,
    })
}