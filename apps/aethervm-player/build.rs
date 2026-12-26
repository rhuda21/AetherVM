//! Gives the program an icon, and a manifest, which makes Windows draw its dialogs in the current
//! style.

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    let manifest = env::current_dir().unwrap().join("aethervm.manifest");
    println!("cargo:rerun-if-changed=aethervm.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());

    println!("cargo:rerun-if-changed=aethervm.ico");
    let resources = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("icon.res");
    fs::write(&resources, icon_resources(&fs::read("aethervm.ico").unwrap())).unwrap();
    println!("cargo:rustc-link-arg-bins={}", resources.display());
}

/// Converts an icon file to the linker's resource format, as icon number 1.
fn icon_resources(icon: &[u8]) -> Vec<u8> {
    let mut resources = Vec::new();
    add_resource(&mut resources, 0, 0, &[]); // Marks the format
    let count = u16::from_le_bytes([icon[4], icon[5]]);
    let mut group = icon[..6].to_vec();
    for (id, entry) in (1..=count).zip(icon[6..].chunks_exact(16)) {
        let number = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap()) as usize;
        let (size, start) = (number(8), number(12));
        add_resource(&mut resources, RT_ICON, id, &icon[start..start + size]);
        // The same entry, but with the image's number instead of its position
        group.extend(&entry[..12]);
        group.extend(id.to_le_bytes());
    }
    add_resource(&mut resources, RT_GROUP_ICON, 1, &group);
    resources
}

fn add_resource(resources: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    const HEADER_SIZE: u32 = 32;
    resources.extend((data.len() as u32).to_le_bytes());
    resources.extend(HEADER_SIZE.to_le_bytes());
    for number in [0xFFFF, kind, 0xFFFF, id] {
        resources.extend(number.to_le_bytes());
    }
    resources.extend([0; 16]); // Versions, flags and language
    resources.extend(data);
    resources.resize(resources.len().next_multiple_of(4), 0);
}
