//! Finds the renderer that runs the guest's graphics on the host's GPU.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const RENDERER: &str = "emulator/lib64/libgfxstream_backend.dll";

/// Where AetherVM's installer puts the emulator's renderer, beside the programs.
const OWN_SDK: &str = "sdk";

/// Looks for the Android SDK's emulator, which includes the renderer.
pub fn find_renderer() -> Option<PathBuf> {
    let own = env::current_exe().ok().map(|program| program.with_file_name(OWN_SDK));
    let from_variables = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].into_iter().filter_map(env::var_os);
    let default = env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Android/Sdk"));
    let on_drives = ('C'..='Z').map(|drive| PathBuf::from(format!("{drive}:/Android/Sdk")));
    own.into_iter()
        .chain(from_variables.map(PathBuf::from))
        .chain(default)
        .chain(on_drives)
        // The renderer's own loader needs backslashes.
        .map(|sdk| sdk.join(RENDERER).components().collect())
        .find(|path: &PathBuf| path.is_file())
}

const LAYER: &str = "aethervm_vulkan.dll";
const LAYER_NAME: &str = "VK_LAYER_AETHERVM_linux_guest";
/// The extensions that the layer handles
const LINUX_ONLY: [&str; 3] = [
    "VK_KHR_external_memory_fd",
    "VK_EXT_external_memory_dma_buf",
    "VK_EXT_image_drm_format_modifier",
];

/// Puts AetherVM's Vulkan layer in front of the graphics driver, which Linux guests need. Its
/// description is written to `folder`. Must be called before the renderer starts.
pub fn add_linux_layer(folder: &Path) -> io::Result<()> {
    let layer = env::current_exe()?.with_file_name(LAYER);
    if !layer.is_file() {
        return Err(io::Error::other(format!("{} is missing", layer.display())));
    }
    let path = layer.display().to_string().replace('\\', "/");
    // Otherwise Windows' Vulkan refuses them before the layer can take them out.
    let extensions = LINUX_ONLY
        .map(|name| format!("{{\"name\": \"{name}\", \"spec_version\": \"1\", \"entrypoints\": []}}"))
        .join(", ");
    let manifest = format!(
        "{{\"file_format_version\": \"1.2.0\", \"layer\": {{\"name\": \"{LAYER_NAME}\", \
         \"type\": \"GLOBAL\", \"library_path\": \"{path}\", \"api_version\": \"1.3.0\", \
         \"implementation_version\": \"1\", \"description\": \"AetherVM\", \
         \"device_extensions\": [{extensions}]}}}}"
    );
    fs::write(folder.join("vulkan layer.json"), manifest)?;
    // Nothing else reads the variables at this point.
    unsafe {
        env::set_var("VK_ADD_LAYER_PATH", folder);
        env::set_var("VK_INSTANCE_LAYERS", LAYER_NAME);
    }
    Ok(())
}
