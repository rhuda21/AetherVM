//! Saves pictures as PNG files.

use std::io;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::core::{HSTRING, Result};

/// A place for a new screenshot, named after the time. The folder is made if it is missing.
pub fn new_file(folder: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let t = unsafe { GetLocalTime() };
    Ok(folder.join(format!(
        "Screenshot {}-{:02}-{:02} {:02}.{:02}.{:02}.{:03}.png",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )))
}

/// Saves a picture whose pixels are blue, green, red and an unused byte.
pub fn save(file: &Path, (width, height): (u32, u32), pixels: &[u8]) -> Result<()> {
    let colours: Vec<u8> = pixels.chunks_exact(4).flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]).collect();
    unsafe {
        // Doing it again does no harm.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(file), GENERIC_WRITE.0)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.SetSize(width, height)?;
        frame.SetPixelFormat(&mut GUID_WICPixelFormat24bppBGR.clone())?;
        frame.WritePixels(height, width * 3, &colours)?;
        frame.Commit()?;
        encoder.Commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_becomes_a_png_file() {
        let folder = std::env::temp_dir().join(format!("aethervm shots {}", std::process::id()));
        let file = new_file(&folder).unwrap();
        save(&file, (2, 1), &[1, 2, 3, 0, 4, 5, 6, 0]).unwrap();
        let png = std::fs::read(&file).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        assert_eq!(png[16..24], [0, 0, 0, 2, 0, 0, 0, 1]);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
