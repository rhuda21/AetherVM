//! Finds the renderer that runs Android's graphics on the host's GPU.

use std::env;
use std::path::PathBuf;

const RENDERER: &str = "emulator/lib64/libgfxstream_backend.dll";

/// Looks for the Android SDK's emulator, which includes the renderer.
pub fn find_renderer() -> Option<PathBuf> {
    let from_variables = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].into_iter().filter_map(env::var_os);
    let default = env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Android/Sdk"));
    let on_drives = ('C'..='Z').map(|drive| PathBuf::from(format!("{drive}:/Android/Sdk")));
    from_variables
        .map(PathBuf::from)
        .chain(default)
        .chain(on_drives)
        // The renderer's own loader needs backslashes.
        .map(|sdk| sdk.join(RENDERER).components().collect())
        .find(|path: &PathBuf| path.is_file())
}
