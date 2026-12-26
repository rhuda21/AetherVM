//! Gives the program a manifest, which makes Windows draw its dialogs in the current style.

fn main() {
    let manifest = std::env::current_dir().unwrap().join("aethervm.manifest");
    println!("cargo:rerun-if-changed=aethervm.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());
}
