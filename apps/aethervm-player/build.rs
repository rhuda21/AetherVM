//! Gives the program an icon, and a manifest, which makes Windows draw its dialogs in the current
//! style. Also builds AetherVM Tools, the program for Windows machines (see `tools`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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

    build_tools(resources.parent().unwrap());
}

/// Builds AetherVM Tools with the C compiler that comes with the linker, since Rust's own library
/// needs a newer Windows than it is for.
fn build_tools(out: &Path) {
    println!("cargo:rerun-if-changed=tools");
    let source = env::current_dir().unwrap().join("tools");
    let script = format!(
        "@call \"{}\" >nul 2>nul\r\n\
         @cl /nologo /O1 /Oi- /GS- /Zl /W4 /WX /wd4996 /arch:IA32 /Fo:tools.obj \"{}\" icon.res /link \
         /NODEFAULTLIB /ENTRY:start /SUBSYSTEM:WINDOWS,5.01 /FIXED /DYNAMICBASE:NO /NXCOMPAT:NO \
         /SAFESEH:NO /MANIFEST:EMBED \"/MANIFESTINPUT:{}\" /OUT:tools.exe \
         kernel32.lib user32.lib advapi32.lib\r\n",
        find_compiler().display(),
        source.join("tools.c").display(),
        source.join("tools.manifest").display(),
    );
    fs::write(out.join("tools.cmd"), script).unwrap();
    let output = Command::new("cmd").args(["/d", "/c", ".\\tools.cmd"]).current_dir(out).output();
    let output = output.expect("cannot run the C compiler");
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(output.status.success(), "AetherVM Tools cannot be built:\n{text}");

    // The linker refuses versions as old as Windows 95, which the program does run on.
    let program = out.join("tools.exe");
    let mut data = fs::read(&program).unwrap();
    let header = u32::from_le_bytes(data[0x3C..0x40].try_into().unwrap()) as usize + 24;
    const SYSTEM_VERSION: usize = 40;
    const SUBSYSTEM_VERSION: usize = 48;
    for place in [SYSTEM_VERSION, SUBSYSTEM_VERSION] {
        data[header + place..][..4].copy_from_slice(&[4, 0, 0, 0]);
    }
    fs::write(&program, data).unwrap();
}

/// The script of Visual Studio that prepares its compiler for 32-bit programs.
fn find_compiler() -> PathBuf {
    let programs = env::var_os("ProgramFiles(x86)").expect("no folder for programs");
    let finder = Path::new(&programs).join("Microsoft Visual Studio/Installer/vswhere.exe");
    let mut finder = Command::new(finder);
    finder.args(["-latest", "-all", "-products", "*", "-property", "installationPath", "-utf8"]);
    let output = finder.output().expect("Visual Studio's build tools are missing");
    let folder = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Path::new(&folder).join("VC/Auxiliary/Build/vcvarsamd64_x86.bat")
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
