//! Android Verified Boot: computes the digest a bootloader would pass to `init`.

use std::error::Error;
use std::fs;
use std::path::Path;
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};

const HEADER_SIZE: usize = 256;
const FOOTER_SIZE: usize = 64;
const TAG_CHAIN_PARTITION: u64 = 4;

pub struct VbmetaDigest {
    pub size: usize,
    pub sha256: String,
}

/// Hashes `vbmeta` followed by the metadata of every partition it chains to, in order.
pub fn vbmeta_digest(image_dir: &Path) -> Result<VbmetaDigest, Box<dyn Error>> {
    let mut data = Vec::new();
    collect(image_dir, "vbmeta", &mut data)?;

    let mut hash = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, &data, &mut hash).ok()? };
    Ok(VbmetaDigest {
        size: data.len(),
        sha256: hash.iter().map(|b| format!("{b:02x}")).collect(),
    })
}

fn collect(image_dir: &Path, partition: &str, out: &mut Vec<u8>) -> Result<(), Box<dyn Error>> {
    let path = image_dir.join(format!("{partition}.img"));
    let image = fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let (vbmeta, chained) =
        parse(&image).ok_or_else(|| format!("{} has no valid AVB metadata", path.display()))?;
    out.extend_from_slice(vbmeta);
    for name in chained {
        collect(image_dir, name, out)?;
    }
    Ok(())
}

/// Returns an image's vbmeta block and the partitions it chains to.
fn parse(image: &[u8]) -> Option<(&[u8], Vec<&str>)> {
    // Partitions with content keep the block near their end, located by a footer.
    let vbmeta = if image.starts_with(b"AVB0") {
        image
    } else {
        let footer = image.get(image.len().checked_sub(FOOTER_SIZE)?..)?;
        if !footer.starts_with(b"AVBf") {
            return None;
        }
        image.get(be64(footer, 20)?..)?
    };
    if !vbmeta.starts_with(b"AVB0") {
        return None;
    }
    let auth_size = be64(vbmeta, 12)?;
    let aux_size = be64(vbmeta, 20)?;
    let aux_start = HEADER_SIZE.checked_add(auth_size)?;
    let vbmeta = vbmeta.get(..aux_start.checked_add(aux_size)?)?;

    let descriptors = vbmeta.get(aux_start.checked_add(be64(vbmeta, 96)?)?..)?;
    let mut descriptors = descriptors.get(..be64(vbmeta, 104)?)?;
    let mut chained = Vec::new();
    while !descriptors.is_empty() {
        let len = be64(descriptors, 8)?.checked_add(16)?;
        let descriptor = descriptors.get(..len)?;
        if be64(descriptor, 0)? as u64 == TAG_CHAIN_PARTITION {
            let name_len = u32::from_be_bytes(descriptor.get(20..24)?.try_into().ok()?) as usize;
            chained.push(std::str::from_utf8(descriptor.get(92..)?.get(..name_len)?).ok()?);
        }
        descriptors = &descriptors[len..];
    }
    Some((vbmeta, chained))
}

fn be64(data: &[u8], offset: usize) -> Option<usize> {
    let bytes = data.get(offset..offset.checked_add(8)?)?;
    usize::try_from(u64::from_be_bytes(bytes.try_into().ok()?)).ok()
}
