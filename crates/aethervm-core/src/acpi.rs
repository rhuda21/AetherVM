use crate::devices::dma::Dma;
use crate::devices::fw_cfg::TableLoader;
use crate::devices::pci;
use crate::devices::sound_blaster;
use crate::devices::tpm;
use crate::memory::{GuestMemory, OLD_SCREEN};

const TABLES_ADDR: usize = 0x000E_0000;
// Relative to the first table
const RSDP: usize = 0x0;
const RSDT: usize = 0x100;
const TPM2: usize = 0x180;
const MADT: usize = 0x200;
const FADT: usize = 0x300;
const FACS: usize = 0x400;
const DSDT: usize = 0x440;

/// Who reads the tables.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reader {
    /// Linux, right at its start. It gets the minimum that it needs.
    Linux,
    /// Any system that UEFI firmware starts
    Uefi,
    /// Any system that a BIOS starts, which may be old
    Bios,
}

/// Devices that only some machines have
#[derive(Clone, Copy, Default)]
pub struct Devices {
    pub sound_blaster: bool,
    pub tpm: bool,
}

/// Where PCI devices may be placed in memory: from the first up to, not including, the second address.
struct Windows {
    low: (u32, u32),
    high: (u64, u64),
}

fn acpi_checksum(data: &[u8]) -> u8 {
    let sum = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

/// Prefixes `body` with an AML PkgLength, which counts its own bytes.
fn aml_package(body: &[u8]) -> Vec<u8> {
    let mut out = if body.len() + 1 < 0x40 {
        vec![body.len() as u8 + 1]
    } else {
        let len = body.len() + 2;
        assert!(len < 0x1000, "AML package too long");
        vec![0x40 | (len & 0xF) as u8, (len >> 4) as u8]
    };
    out.extend_from_slice(body);
    out
}

/// AML for what Windows wants to know besides, equivalent to:
///
/// ```text
/// Scope (\_SB) {
///     Device (KBD0) { // PS/2 keyboard
///         Name (_HID, EisaId ("PNP0303"))
///         Name (_CRS, ResourceTemplate () { IO (0x60), IO (0x64), IRQNoFlags () {1} })
///     }
/// }
/// Scope (\_PR) { Processor (CP00, 0, 0, 0) {}... }
/// ```
fn windows_aml(cpu_count: u32, reader: Reader, devices: Devices) -> Vec<u8> {
    let keyboard = old_device_aml("KBD0", 0x0303, &[(0x60, 1), (0x64, 1)], Some(1), &[]);
    let system = if reader == Reader::Bios {
        // Windows XP's ACPI driver crashes if a device with an interrupt starts before the PCI bus.
        // So they are where they really are, behind the board's part for old devices:
        //     Scope (\_SB.PCI0) { Device (ISA0) { Name (_ADR, 0x00010000) ... } }
        let mut old = b"ISA0\x08_ADR\x0C\0\0\x01\0".to_vec();
        old.extend(keyboard);
        old.extend(old_device_aml("RTC0", 0x0B00, &[(0x70, 2)], Some(8), &[]));
        // Not to be used for anything else
        let taken = [(PM1_STATUS, 64), (0x510, 12), (0x4D0, 2)];
        old.extend(old_device_aml("RES0", 0x0C02, &taken, None, &[]));
        if devices.sound_blaster {
            // The number that Microsoft gave to cards that work like a Sound Blaster 16
            const NUMBER: u16 = 0xB003;
            let ports = [(sound_blaster::FIRST_PORT, sound_blaster::PORT_COUNT)];
            let line = Some(sound_blaster::USUAL_LINE as u8);
            let channels = &sound_blaster::USUAL_CHANNELS;
            old.extend(old_device_aml("SND0", NUMBER, &ports, line, channels));
        }
        [b"\\\x2E_SB_PCI0\x5B\x82", &aml_package(&old)[..]].concat()
    } else {
        let tpm = if devices.tpm { tpm_aml() } else { Vec::new() };
        [b"\\_SB_", &keyboard[..], &tpm].concat()
    };

    let mut processors = b"\\_PR_".to_vec();
    for id in 0..cpu_count {
        let mut processor = format!("CP{id:02X}").into_bytes();
        processor.extend([id as u8, 0, 0, 0, 0, 0]); // No registers for power management
        processors.extend([0x5B, 0x83]);
        processors.extend(aml_package(&processor));
    }
    let scope = |body: &[u8]| [&[0x10], &aml_package(body)[..]].concat();
    [scope(&system), scope(&processors)].concat()
}

/// AML for the TPM, equivalent to:
///
/// ```text
/// Device (TPM0) {
///     Name (_HID, "MSFT0101")
///     Name (_CRS, ResourceTemplate () { Memory32Fixed (ReadWrite, its registers) })
/// }
/// ```
fn tpm_aml() -> Vec<u8> {
    let mut buffer = vec![0x0A, 14, 0x86, 9, 0, 1];
    buffer.extend(tpm::BASE.to_le_bytes());
    buffer.extend(tpm::SIZE.to_le_bytes());
    buffer.extend([0x79, 0]);
    let mut device = b"TPM0\x08_HID\x0DMSFT0101\0\x08_CRS\x11".to_vec();
    device.extend(aml_package(&buffer));
    [&[0x5B, 0x82], &aml_package(&device)[..]].concat()
}

/// AML for a device from the time before PCI, with its PNP number, its ports, its interrupt
/// and its DMA channels.
fn old_device_aml(
    name: &str,
    number: u16,
    ports: &[(u16, u8)],
    line: Option<u8>,
    channels: &[usize],
) -> Vec<u8> {
    let mut resources = Vec::new();
    for &(port, count) in ports {
        let [low, high] = port.to_le_bytes();
        resources.extend([0x47, 0x01, low, high, low, high, 1, count]);
    }
    if let Some(line) = line {
        let [low, high] = (1u16 << line).to_le_bytes();
        resources.extend([0x22, low, high]);
    }
    for channel in channels {
        const WIDTH_16: u8 = 2;
        let width = if Dma::is_wide(*channel) { WIDTH_16 } else { 0 };
        resources.extend([0x2A, 1 << channel, width]);
    }
    resources.extend([0x79, 0]);
    let mut buffer = vec![0x0A, resources.len() as u8];
    buffer.extend(resources);
    let mut device = name.as_bytes().to_vec();
    device.extend(b"\x08_HID\x0C\x41\xD0");
    device.extend(number.to_be_bytes());
    device.extend(b"\x08_CRS\x11");
    device.extend(aml_package(&buffer));
    [&[0x5B, 0x82], &aml_package(&device)[..]].concat()
}

/// AML for the PCI root bus, equivalent to:
///
/// ```text
/// Scope (\_SB) { Device (PCI0) {
///     Name (_HID, EisaId ("PNP0A03"))
///     Name (_CRS, ResourceTemplate () {
///         WordBusNumber (0..0), IO (0xCF8, 8 ports), DWordMemory (PCI MMIO window),
///         QWordMemory (shared memory window), WordIO (ports of PCI devices)
///     })
///     Name (_PRT, Package () { Package () { slot, INTA, 0, I/O APIC input }... })
/// } }
/// ```
fn pci_root_aml(windows: &Windows, reader: Reader) -> Vec<u8> {
    let is_old = reader == Reader::Bios;
    let mut crs = vec![0x88, 0x0D, 0x00, 2, 0x0C, 0x00]; // Word address space: bus numbers
    for word in [0u16, 0, 0, 0, 1] {
        crs.extend(word.to_le_bytes()); // Granularity, min, max, translation, length
    }
    crs.extend([0x47, 0x01, 0xF8, 0x0C, 0xF8, 0x0C, 0x01, 0x08]); // Config ports
    crs.extend([0x87, 0x17, 0x00, 0, 0x0C, 0x01]); // DWord address space: read/write memory
    let (start, end) = windows.low;
    for dword in [0, start, end - 1, 0, end - start] {
        crs.extend(dword.to_le_bytes());
    }
    if is_old {
        // The old graphics card. Windows XP does not understand the next kind.
        crs.extend([0x87, 0x17, 0x00, 0, 0x0C, 0x01]);
        let (start, end) = (OLD_SCREEN.start as u32, OLD_SCREEN.end as u32);
        for dword in [0, start, end - 1, 0, end - start] {
            crs.extend(dword.to_le_bytes());
        }
    } else {
        crs.extend([0x8A, 0x2B, 0x00, 0, 0x0C, 0x07]); // QWord: prefetchable read/write memory
        let (start, end) = windows.high;
        for qword in [0, start, end - 1, 0, end - start] {
            crs.extend(qword.to_le_bytes());
        }
    }
    // Devices like disk controllers and graphics cards also use the ports from before PCI.
    let ports = if is_old { vec![(0, 0xCF8), (0xD00, 0x1_0000)] } else { vec![pci::PORTS] };
    for (start, end) in ports {
        crs.extend([0x88, 0x0D, 0x00, 1, 0x0C, 0x03]); // Word address space: ports
        for word in [0, start, end - 1, 0, end - start] {
            crs.extend((word as u16).to_le_bytes());
        }
    }
    crs.extend([0x79, 0x00]); // End tag

    let mut buffer = vec![0x0A, crs.len() as u8];
    buffer.extend(crs);

    let mut device = b"PCI0".to_vec();
    device.extend(b"\x08_HID\x0C\x41\xD0\x0A\x03");
    device.extend(b"\x08_CRS\x11");
    device.extend(aml_package(&buffer));

    // Which input of the I/O APIC the interrupt line of each slot leads to
    const SLOTS: u8 = 32;
    let mut routes = vec![SLOTS];
    for slot in 0..SLOTS as u16 {
        let input = pci::interrupt_input(slot as usize) as u8;
        let [low, high] = slot.to_le_bytes();
        let route = [4, 0x0C, 0xFF, 0xFF, low, high, 0, 0, 0x0A, input];
        routes.push(0x12);
        routes.extend(aml_package(&route));
    }
    device.extend(b"\x08_PRT\x12");
    device.extend(aml_package(&routes));

    let mut scope = b"\\_SB_\x5B\x82".to_vec();
    scope.extend(aml_package(&device));

    let mut aml = vec![0x10];
    aml.extend(aml_package(&scope));
    aml
}

/// The port of the power management control register, with its bit that starts a sleep state.
pub const PM1_STATUS: u16 = 0x600;
pub const PM1_ENABLE: u16 = 0x602;
pub const PM1_CONTROL: u16 = 0x604;
pub const PM_TIMER: u16 = 0x608;
pub const SLEEP_ENABLE: u32 = 1 << 13;

/// AML for `Name (_S5, Package () { 0, 0, 0, 0 })`: writing 0 as the sleep type switches the
/// machine off. It is the only sleep state.
const POWER_OFF_AML: &[u8] = b"\x08_S5_\x12\x06\x04\0\0\0\0";

/// CPUs that fit between the MADT and the FADT.
pub const MAX_CPUS: u32 = 16;

/// Writes the tables into BIOS ROM space (0xE0000), where Linux looks for them.
pub fn write_acpi_tables(mem: &GuestMemory, cpu_count: u32) {
    let windows = Windows {
        low: (pci::MMIO_BASE, pci::MMIO_BASE + pci::MMIO_SIZE),
        high: (pci::SHARED_MEMORY_BASE, pci::SHARED_MEMORY_BASE + pci::SHARED_MEMORY_SIZE),
    };
    mem.write_bytes(TABLES_ADDR, &build_tables(TABLES_ADDR as u32, cpu_count, &windows, Reader::Linux, Devices::default()));
}

/// The files with which the firmware makes the tables. It places the devices itself, and the tables
/// too: `loader` tells it which places in them depend on that.
pub fn firmware_files(
    mem: &GuestMemory,
    cpu_count: u32,
    reader: Reader,
    devices: Devices,
) -> Vec<(&'static str, Vec<u8>)> {
    const FIRST: &str = "etc/acpi/rsdp";
    const TABLES: &str = "etc/acpi/tables";
    let low_end = mem.regions().next().map_or(0, |(start, size)| start + size) as u32;
    // OVMF uses the end of what the processor can address, but at most 46 bits.
    let address_bits = std::arch::x86_64::__cpuid(0x8000_0008).eax & 0xFF;
    // The BIOS begins at the end of the space, below the I/O APIC.
    const BIOS_WINDOW_END: u32 = 0xFEC0_0000;
    let end = match reader {
        Reader::Bios => BIOS_WINDOW_END,
        _ => pci::MMIO_BASE + pci::MMIO_SIZE,
    };
    let windows = Windows {
        low: (low_end, end),
        high: (pci::SHARED_MEMORY_BASE, 1 << address_bits.clamp(36, 46)),
    };
    let mut tables = build_tables(0, cpu_count, &windows, reader, devices);
    let first = tables[RSDP..RSDP + RSDP_SIZE].to_vec();
    let mut loader = TableLoader::default().load(FIRST, 16, true).load(TABLES, 64, false);
    let mut pointers =
        vec![(FADT + 36, FACS), (FADT + 40, DSDT), (RSDT + 36, MADT), (RSDT + 40, FADT)];
    if devices.tpm {
        pointers.push((RSDT + 44, TPM2));
    }
    for (offset, target) in pointers {
        debug_assert_eq!(tables[offset..offset + 4], (target as u32).to_le_bytes());
        loader = loader.point(TABLES, offset as u32, TABLES);
    }
    for table in [FADT, RSDT] {
        let size = u32::from_le_bytes(tables[table + 4..table + 8].try_into().unwrap());
        tables[table + 9] = 0;
        loader = loader.sum(TABLES, table as u32 + 9, table as u32, size);
    }
    let mut first = first;
    first[8] = 0;
    loader = loader.point(FIRST, 16, TABLES).sum(FIRST, 8, 0, RSDP_SIZE as u32);
    vec![(FIRST, first), (TABLES, tables), ("etc/table-loader", loader.into_bytes())]
}

const RSDP_SIZE: usize = 20;

/// Makes ACPI tables (RSDP -> RSDT -> MADT + FADT -> DSDT) for the address `base`, including ISA
/// Interrupt Source Overrides so Linux maps IRQ 4 (COM1) -> GSI 4 on the I/O APIC.
fn build_tables(
    base: u32,
    cpu_count: u32,
    windows: &Windows,
    reader: Reader,
    devices: Devices,
) -> Vec<u8> {
    let complete = reader != Reader::Linux;
    // Windows XP knows version 3 too, but older ones only the first.
    let is_long = reader == Reader::Uefi;
    let mut tables = Vec::new();
    let mut place = |at: usize, table: &[u8]| {
        if tables.len() < at + table.len() {
            tables.resize(at + table.len(), 0);
        }
        tables[at..at + table.len()].copy_from_slice(table);
    };
    let address = |table: usize| (base + table as u32).to_le_bytes();
    assert!((1..=MAX_CPUS).contains(&cpu_count));
    // 1. MADT ("APIC"):
    //    Header (36) + Local APIC Addr (4) + Flags (4)
    //    + I/O APIC (12) + 2x Interrupt Source Override (20) + Processor Local APIC (8) per CPU
    let mut madt = vec![0u8; 76];
    for id in 0..cpu_count as u8 {
        madt.extend([0, 8, id, id, 1, 0, 0, 0]); // ACPI CPU ID, APIC ID, Flags 1 = Enabled
    }
    let madt_len = madt.len() as u32;
    madt[0..4].copy_from_slice(b"APIC");
    madt[4..8].copy_from_slice(&madt_len.to_le_bytes());
    madt[8] = 1; // Revision
    madt[10..16].copy_from_slice(b"AETHER");
    madt[16..24].copy_from_slice(b"AETHERVM");
    madt[24..28].copy_from_slice(&1u32.to_le_bytes());

    // Local APIC address = 0xFEE00000, Flags = whether there is a dual-8259 legacy PIC
    madt[36..40].copy_from_slice(&0xFEE0_0000u32.to_le_bytes());
    madt[40..44].copy_from_slice(&u32::from(reader == Reader::Bios).to_le_bytes());

    // Subtable 0: I/O APIC (Type 1, Len 12, I/O APIC ID 0, Reserved 0, Addr 0xFEC00000, GSI Base 0)
    madt[44] = 1;
    madt[45] = 12;
    madt[46] = 0;
    madt[47] = 0;
    madt[48..52].copy_from_slice(&0xFEC0_0000u32.to_le_bytes());
    madt[52..56].copy_from_slice(&0u32.to_le_bytes());

    // Subtable 1: Interrupt Source Override (Type 2, Len 10): ISA IRQ 0 -> GSI 2 (edge, active-high)
    madt[56] = 2;
    madt[57] = 10;
    madt[58] = 0; // Bus = 0 (ISA)
    madt[59] = 0; // Source = IRQ 0
    madt[60..64].copy_from_slice(&2u32.to_le_bytes()); // GSI = 2
    madt[64..66].copy_from_slice(&0x0000u16.to_le_bytes()); // Flags = 0 (conforms: edge, active-high)

    // Subtable 2: Interrupt Source Override (Type 2, Len 10): ISA IRQ 4 (COM1) -> GSI 4 (edge, active-high)
    madt[66] = 2;
    madt[67] = 10;
    madt[68] = 0; // Bus = 0 (ISA)
    madt[69] = 4; // Source = IRQ 4
    madt[70..74].copy_from_slice(&4u32.to_le_bytes()); // GSI = 4
    madt[74..76].copy_from_slice(&0x0005u16.to_le_bytes()); // Flags = 0x5 (Active-High = 1, Edge-Triggered = 1)

    madt[9] = acpi_checksum(&madt);
    place(MADT, &madt);

    // 2. DSDT: 36-byte header, then AML describing the PCI root bus
    let mut dsdt = vec![0u8; 36];
    dsdt.extend(pci_root_aml(windows, reader));
    dsdt.extend(POWER_OFF_AML);
    if complete {
        dsdt.extend(windows_aml(cpu_count, reader, devices));
    }
    let dsdt_len = dsdt.len() as u32;
    dsdt[0..4].copy_from_slice(b"DSDT");
    dsdt[4..8].copy_from_slice(&dsdt_len.to_le_bytes());
    dsdt[8] = 1;
    dsdt[10..16].copy_from_slice(b"AETHER");
    dsdt[16..24].copy_from_slice(b"AETHERVM");
    dsdt[24..28].copy_from_slice(&1u32.to_le_bytes());
    dsdt[9] = acpi_checksum(&dsdt);
    place(DSDT, &dsdt);

    // 3. FACS: a place for the system to talk to the firmware about sleeping
    let mut facs = [0u8; 64];
    facs[0..4].copy_from_slice(b"FACS");
    facs[4..8].copy_from_slice(&64u32.to_le_bytes());
    place(FACS, &facs);

    // 4. FADT ("FACP") (length 116 bytes in ACPI 1.0 and 244 in ACPI 2.0)
    let mut fadt = vec![0u8; if is_long { 244 } else { 116 }];
    let fadt_len = fadt.len() as u32;
    fadt[0..4].copy_from_slice(b"FACP");
    fadt[4..8].copy_from_slice(&fadt_len.to_le_bytes());
    fadt[8] = if is_long { 3 } else { 1 }; // Revision
    fadt[10..16].copy_from_slice(b"AETHER");
    fadt[16..24].copy_from_slice(b"AETHERVM");
    fadt[24..28].copy_from_slice(&1u32.to_le_bytes());

    fadt[36..40].copy_from_slice(&address(FACS));
    fadt[40..44].copy_from_slice(&address(DSDT));
    fadt[46..48].copy_from_slice(&9u16.to_le_bytes());
    fadt[48..52].copy_from_slice(&0u32.to_le_bytes());
    fadt[56..60].copy_from_slice(&(PM1_STATUS as u32).to_le_bytes());
    fadt[64..68].copy_from_slice(&(PM1_CONTROL as u32).to_le_bytes());
    fadt[76..80].copy_from_slice(&(PM_TIMER as u32).to_le_bytes());
    fadt[88] = 4;
    fadt[89] = 2;
    fadt[91] = 4;
    // Caches can be written back, and the timer has 32 bits
    let mut flags = 1u32 << 0 | 1 << 8;
    if complete {
        fadt[96..98].copy_from_slice(&0x0FFFu16.to_le_bytes()); // No deeper idle states
        fadt[98..100].copy_from_slice(&0x0FFFu16.to_le_bytes());
        fadt[108] = 0x32; // Where the clock keeps the century
        fadt[109] = 0x03; // There are old devices such as a PS/2 keyboard
        flags |= 1 << 2 | 1 << 4 | 1 << 5; // Processors can halt, and there are no buttons.
    }
    if is_long {
        flags |= 1 << 10; // There is a register to restart.
        const RESET_PORT: u16 = 0xCF9;
        const RESET: u8 = 6;
        let mut port = |at: usize, port: u16, bits: u8, access: u8| {
            fadt[at..at + 4].copy_from_slice(&[1, bits, 0, access]);
            fadt[at + 4..at + 6].copy_from_slice(&port.to_le_bytes());
        };
        port(116, RESET_PORT, 8, 1);
        port(148, PM1_STATUS, 32, 2);
        port(172, PM1_CONTROL, 16, 2);
        port(208, PM_TIMER, 32, 3);
        fadt[128] = RESET;
    }
    fadt[112..116].copy_from_slice(&flags.to_le_bytes());

    fadt[9] = acpi_checksum(&fadt);
    place(FADT, &fadt);

    // 5. TPM2: where the registers are is only in the DSDT.
    if devices.tpm {
        const USES_REGISTERS: u32 = 6;
        let mut table = vec![0u8; 52];
        table[0..4].copy_from_slice(b"TPM2");
        table[4..8].copy_from_slice(&52u32.to_le_bytes());
        table[8] = 3; // Revision
        table[10..16].copy_from_slice(b"AETHER");
        table[16..24].copy_from_slice(b"AETHERVM");
        table[24..28].copy_from_slice(&1u32.to_le_bytes());
        table[48..52].copy_from_slice(&USES_REGISTERS.to_le_bytes());
        table[9] = acpi_checksum(&table);
        place(TPM2, &table);
    }

    // 6. RSDT (Header 36 + 2 or 3 pointers * 4)
    let mut rsdt = vec![0u8; if devices.tpm { 48 } else { 44 }];
    let rsdt_len = rsdt.len() as u32;
    rsdt[0..4].copy_from_slice(b"RSDT");
    rsdt[4..8].copy_from_slice(&rsdt_len.to_le_bytes());
    rsdt[8] = 1;
    rsdt[10..16].copy_from_slice(b"AETHER");
    rsdt[16..24].copy_from_slice(b"AETHERVM");
    rsdt[24..28].copy_from_slice(&1u32.to_le_bytes());
    rsdt[36..40].copy_from_slice(&address(MADT));
    rsdt[40..44].copy_from_slice(&address(FADT));
    if devices.tpm {
        rsdt[44..48].copy_from_slice(&address(TPM2));
    }
    rsdt[9] = acpi_checksum(&rsdt);
    place(RSDT, &rsdt);

    // 7. RSDP (20 bytes for ACPI 1.0)
    let mut rsdp = [0u8; RSDP_SIZE];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"AETHER");
    rsdp[15] = 0; // Revision 0 (ACPI 1.0)
    rsdp[16..20].copy_from_slice(&address(RSDT));
    rsdp[8] = acpi_checksum(&rsdp);
    place(RSDP, &rsdp);
    tables
}