//! The translator for ARM apps, laid out like the `/system` of Android. See `system_files` for how
//! Android gets it.

use std::path::Path;

const LIBRARY: &str = "libberberis_arm64.so";

/// Whether there is a translator in `dir`.
pub fn is_installed(dir: &Path) -> bool {
    dir.join("system/lib64").join(LIBRARY).exists()
}

/// The translator optimizes busy pieces of code from this many instructions on. It would leave out
/// all below 20, but games spend half of their time in such small ones. With this, Roblox needs a
/// seventh less processor time for a frame. Optimizing even smaller ones takes that away again.
const SMALLEST_OPTIMIZED: u32 = 6;

/// Tells Android which translator to use, for which processor.
pub fn properties() -> String {
    format!(
        "ro.dalvik.vm.native.bridge={LIBRARY}\nro.dalvik.vm.isa.arm64=x86_64\n\
         berberis.gearup_min_insns={SMALLEST_OPTIMIZED}\n"
    )
}
