use crate::memory::GuestMemory;

const RSDP_ADDR: usize = 0x000E_0000;
const RSDT_ADDR: usize = 0x000E_0100;
const MADT_ADDR: usize = 0x000E_0200;
const FADT_ADDR: usize = 0x000E_0300;
const DSDT_ADDR: usize = 0x000E_0400;

fn acpi_checksum(data: &[u8]) -> u8 {
    let sum = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

/// Writes minimal ACPI 1.0 tables (RSDP -> RSDT -> MADT + FADT -> DSDT) into BIOS ROM space (0xE0000)
/// including ISA Interrupt Source Overrides so Linux maps IRQ 4 (COM1) -> GSI 4 on the I/O APIC.
pub fn write_acpi_tables(mem: &GuestMemory) {
    // 1. MADT ("APIC") at 0xE0200:
    //    Header (36) + Local APIC Addr (4) + Flags (4)
    //    + Processor Local APIC (8) + I/O APIC (12) + 2x Interrupt Source Override (20) = 84 bytes
    let mut madt = vec![0u8; 84];
    let madt_len = madt.len() as u32;
    madt[0..4].copy_from_slice(b"APIC");
    madt[4..8].copy_from_slice(&madt_len.to_le_bytes());
    madt[8] = 1; // Revision
    madt[10..16].copy_from_slice(b"AETHER");
    madt[16..24].copy_from_slice(b"AETHERVM");
    madt[24..28].copy_from_slice(&1u32.to_le_bytes());

    // Local APIC address = 0xFEE00000, Flags = 0 (no dual-8259 legacy PIC)
    madt[36..40].copy_from_slice(&0xFEE0_0000u32.to_le_bytes());
    madt[40..44].copy_from_slice(&0u32.to_le_bytes());

    // Subtable 0: Processor Local APIC (Type 0, Len 8, ACPI CPU ID 0, APIC ID 0, Flags 1 = Enabled)
    madt[44] = 0;
    madt[45] = 8;
    madt[46] = 0;
    madt[47] = 0;
    madt[48..52].copy_from_slice(&1u32.to_le_bytes());

    // Subtable 1: I/O APIC (Type 1, Len 12, I/O APIC ID 0, Reserved 0, Addr 0xFEC00000, GSI Base 0)
    madt[52] = 1;
    madt[53] = 12;
    madt[54] = 0;
    madt[55] = 0;
    madt[56..60].copy_from_slice(&0xFEC0_0000u32.to_le_bytes());
    madt[60..64].copy_from_slice(&0u32.to_le_bytes());

    // Subtable 2: Interrupt Source Override (Type 2, Len 10): ISA IRQ 0 -> GSI 2 (edge, active-high)
    madt[64] = 2;
    madt[65] = 10;
    madt[66] = 0; // Bus = 0 (ISA)
    madt[67] = 0; // Source = IRQ 0
    madt[68..72].copy_from_slice(&2u32.to_le_bytes()); // GSI = 2
    madt[72..74].copy_from_slice(&0x0000u16.to_le_bytes()); // Flags = 0 (conforms: edge, active-high)

    // Subtable 3: Interrupt Source Override (Type 2, Len 10): ISA IRQ 4 (COM1) -> GSI 4 (edge, active-high)
    madt[74] = 2;
    madt[75] = 10;
    madt[76] = 0; // Bus = 0 (ISA)
    madt[77] = 4; // Source = IRQ 4
    madt[78..82].copy_from_slice(&4u32.to_le_bytes()); // GSI = 4
    madt[82..84].copy_from_slice(&0x0005u16.to_le_bytes()); // Flags = 0x5 (Active-High = 1, Edge-Triggered = 1)

    madt[9] = acpi_checksum(&madt);
    mem.write_bytes(MADT_ADDR, &madt);

    // 2. Empty DSDT ("DSDT") at 0xE0400 (36-byte header, 0 bytes AML)
    let mut dsdt = vec![0u8; 36];
    let dsdt_len = dsdt.len() as u32;
    dsdt[0..4].copy_from_slice(b"DSDT");
    dsdt[4..8].copy_from_slice(&dsdt_len.to_le_bytes());
    dsdt[8] = 1;
    dsdt[10..16].copy_from_slice(b"AETHER");
    dsdt[16..24].copy_from_slice(b"AETHERVM");
    dsdt[24..28].copy_from_slice(&1u32.to_le_bytes());
    dsdt[9] = acpi_checksum(&dsdt);
    mem.write_bytes(DSDT_ADDR, &dsdt);

    // 3. FADT ("FACP") at 0xE0300 (ACPI 1.0 length = 116 bytes)
    let mut fadt = vec![0u8; 116];
    let fadt_len = fadt.len() as u32;
    fadt[0..4].copy_from_slice(b"FACP");
    fadt[4..8].copy_from_slice(&fadt_len.to_le_bytes());
    fadt[8] = 1; // Revision 1
    fadt[10..16].copy_from_slice(b"AETHER");
    fadt[16..24].copy_from_slice(b"AETHERVM");
    fadt[24..28].copy_from_slice(&1u32.to_le_bytes());

    fadt[40..44].copy_from_slice(&(DSDT_ADDR as u32).to_le_bytes());
    fadt[46..48].copy_from_slice(&9u16.to_le_bytes());
    fadt[48..52].copy_from_slice(&0u32.to_le_bytes());
    fadt[56..60].copy_from_slice(&0x600u32.to_le_bytes());
    fadt[64..68].copy_from_slice(&0x604u32.to_le_bytes());
    fadt[76..80].copy_from_slice(&0x608u32.to_le_bytes());
    fadt[88] = 4;
    fadt[89] = 2;
    fadt[91] = 4;
    fadt[112..116].copy_from_slice(&((1u32 << 0) | (1u32 << 8)).to_le_bytes());

    fadt[9] = acpi_checksum(&fadt);
    mem.write_bytes(FADT_ADDR, &fadt);

    // 4. RSDT at 0xE0100 (Header 36 + 2 pointers * 4 = 44 bytes)
    let mut rsdt = vec![0u8; 44];
    let rsdt_len = rsdt.len() as u32;
    rsdt[0..4].copy_from_slice(b"RSDT");
    rsdt[4..8].copy_from_slice(&rsdt_len.to_le_bytes());
    rsdt[8] = 1;
    rsdt[10..16].copy_from_slice(b"AETHER");
    rsdt[16..24].copy_from_slice(b"AETHERVM");
    rsdt[24..28].copy_from_slice(&1u32.to_le_bytes());
    rsdt[36..40].copy_from_slice(&(MADT_ADDR as u32).to_le_bytes());
    rsdt[40..44].copy_from_slice(&(FADT_ADDR as u32).to_le_bytes());
    rsdt[9] = acpi_checksum(&rsdt);
    mem.write_bytes(RSDT_ADDR, &rsdt);

    // 5. RSDP at 0xE0000 (20 bytes for ACPI 1.0)
    let mut rsdp = [0u8; 20];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"AETHER");
    rsdp[15] = 0; // Revision 0 (ACPI 1.0)
    rsdp[16..20].copy_from_slice(&(RSDT_ADDR as u32).to_le_bytes());
    rsdp[8] = acpi_checksum(&rsdp);
    mem.write_bytes(RSDP_ADDR, &rsdp);
}