//! Decoder for the MOV-family instructions guests use to access memory-mapped device registers.

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Operation {
    /// Memory to register. `extend` is `Some(signed)` for MOVZX/MOVSX.
    Load {
        reg: Register,
        reg_size: u8,
        extend: Option<bool>,
    },
    Store(Register),
    StoreImm(u64),
}

/// A general-purpose register index (0 = RAX .. 15 = R15); `high_byte` selects AH/CH/DH/BH.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Register {
    pub index: u8,
    pub high_byte: bool,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Instruction {
    pub len: usize,
    /// Width of the memory access in bytes.
    pub size: u8,
    pub op: Operation,
}

pub fn size_mask(size: u8) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1 << (size as u32 * 8)) - 1
    }
}

/// Decodes a 64-bit mode instruction, or returns `None` if it is not a supported MOV.
pub fn decode(bytes: &[u8]) -> Option<Instruction> {
    let mut i = 0;
    let mut operand16 = false;
    while matches!(bytes.get(i)?, 0x66 | 0x67) {
        operand16 |= bytes[i] == 0x66;
        i += 1;
    }
    let mut rex = 0;
    if bytes.get(i)? & 0xF0 == 0x40 {
        rex = bytes[i];
        i += 1;
    }
    let full_size = match (rex & 8 != 0, operand16) {
        (true, _) => 8,
        (false, true) => 2,
        (false, false) => 4,
    };

    let mut opcode = *bytes.get(i)? as u16;
    i += 1;
    if opcode == 0x0F {
        opcode = 0x0F00 | *bytes.get(i)? as u16;
        i += 1;
    }

    let modrm = *bytes.get(i)?;
    let end = operand_end(bytes, i)?;
    let index = ((modrm >> 3) & 7) | ((rex & 4) << 1);
    let byte_reg = if rex == 0 && index >= 4 {
        Register { index: index - 4, high_byte: true }
    } else {
        Register { index, high_byte: false }
    };
    let reg = Register { index, high_byte: false };

    let load = |size, reg, reg_size, extend| Instruction {
        len: end,
        size,
        op: Operation::Load { reg, reg_size, extend },
    };
    Some(match opcode {
        0x88 => Instruction { len: end, size: 1, op: Operation::Store(byte_reg) },
        0x89 => Instruction { len: end, size: full_size, op: Operation::Store(reg) },
        0x8A => load(1, byte_reg, 1, None),
        0x8B => load(full_size, reg, full_size, None),
        0x0FB6 => load(1, reg, full_size, Some(false)),
        0x0FB7 => load(2, reg, full_size, Some(false)),
        0x0FBE => load(1, reg, full_size, Some(true)),
        0x0FBF => load(2, reg, full_size, Some(true)),
        0xC6 => {
            let imm = *bytes.get(end)? as u64;
            Instruction { len: end + 1, size: 1, op: Operation::StoreImm(imm) }
        }
        0xC7 => {
            let imm_len = full_size.min(4) as usize;
            let mut raw = [0u8; 4];
            raw[..imm_len].copy_from_slice(bytes.get(end..end + imm_len)?);
            // Sign-extension only matters for the 64-bit form; narrower stores are masked.
            let imm = i32::from_le_bytes(raw) as i64 as u64 & size_mask(full_size);
            Instruction { len: end + imm_len, size: full_size, op: Operation::StoreImm(imm) }
        }
        _ => return None,
    })
}

/// Returns the offset just past the ModRM byte, SIB byte and displacement.
fn operand_end(bytes: &[u8], modrm_idx: usize) -> Option<usize> {
    let modrm = *bytes.get(modrm_idx)?;
    let (mode, rm) = (modrm >> 6, modrm & 7);
    let mut end = modrm_idx + 1;
    let mut base = rm;
    if mode != 3 && rm == 4 {
        base = bytes.get(end)? & 7;
        end += 1;
    }
    end += match mode {
        0 if base == 5 => 4,
        1 => 1,
        2 => 4,
        3 => return None, // Register operand: not a memory access.
        _ => 0,
    };
    Some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn low(index: u8) -> Register {
        Register { index, high_byte: false }
    }

    #[test]
    fn loads() {
        // mov eax, [rdi]
        let i = decode(&[0x8B, 0x07]).unwrap();
        assert_eq!((i.len, i.size), (2, 4));
        assert_eq!(i.op, Operation::Load { reg: low(0), reg_size: 4, extend: None });
        // mov ax, [rdi+0x12]
        let i = decode(&[0x66, 0x8B, 0x47, 0x12]).unwrap();
        assert_eq!((i.len, i.size), (4, 2));
        // movzx r9d, byte [rax+rbx]
        let i = decode(&[0x44, 0x0F, 0xB6, 0x0C, 0x18]).unwrap();
        assert_eq!((i.len, i.size), (5, 1));
        assert_eq!(i.op, Operation::Load { reg: low(9), reg_size: 4, extend: Some(false) });
        // mov ah, [rdi]; with REX the same encoding means SPL
        let Operation::Load { reg, .. } = decode(&[0x8A, 0x27]).unwrap().op else { panic!() };
        assert_eq!(reg, Register { index: 0, high_byte: true });
        let Operation::Load { reg, .. } = decode(&[0x40, 0x8A, 0x27]).unwrap().op else { panic!() };
        assert_eq!(reg, low(4));
    }

    #[test]
    fn stores() {
        // mov [rdi+0x14], sil
        let i = decode(&[0x40, 0x88, 0x77, 0x14]).unwrap();
        assert_eq!((i.len, i.size, i.op), (4, 1, Operation::Store(low(6))));
        // mov word [rax+0x1c], 1
        let i = decode(&[0x66, 0xC7, 0x40, 0x1C, 0x01, 0x00]).unwrap();
        assert_eq!((i.len, i.size, i.op), (6, 2, Operation::StoreImm(1)));
        // mov dword [rip+disp32], 0x80000001
        let i = decode(&[0xC7, 0x05, 1, 2, 3, 4, 1, 0, 0, 0x80]).unwrap();
        assert_eq!((i.len, i.size, i.op), (10, 4, Operation::StoreImm(0x8000_0001)));
        // mov qword [r8+0x20], r15
        let i = decode(&[0x4D, 0x89, 0x78, 0x20]).unwrap();
        assert_eq!((i.len, i.size, i.op), (4, 8, Operation::Store(low(15))));
        // mov [rsp-less SIB, disp32], eax
        assert_eq!(decode(&[0x89, 0x04, 0x25, 0, 0, 0, 0]).unwrap().len, 7);
    }

    #[test]
    fn rejects_unsupported_and_truncated() {
        assert_eq!(decode(&[0xF3, 0xA4]), None);
        assert_eq!(decode(&[0x8B]), None);
        assert_eq!(decode(&[0xC7, 0x00, 0x01]), None);
        assert_eq!(decode(&[0x8B, 0xC1]), None);
        assert_eq!(decode(&[]), None);
    }
}
