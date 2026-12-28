//! Describes a monitor the way real ones describe themselves (EDID), so that Linux picks the size
//! of the window instead of guessing one.

const BLOCK: usize = 128;

/// Describes a monitor of the given size in pixels, or returns `None` if the format cannot.
pub fn describe(width: u32, height: u32) -> Option<[u8; BLOCK]> {
    const MOST: u32 = 0xFFF;
    if width == 0 || height == 0 || width > MOST || height > MOST {
        return None;
    }
    let (h_blank, v_blank) = (160, 40);
    // In units of 10 kHz, for 60 pictures a second where the field is large enough
    let clock = ((width + h_blank) * (height + v_blank) * 6 / 1000).min(0xFFFF);
    // The size that gives the usual 96 pixels per inch
    let [width_mm, height_mm] = [width, height].map(|pixels| pixels * 254 / 960);
    let low = |value: u32| value as u8;
    let high = |a: u32, b: u32| ((a >> 8) << 4 | b >> 8) as u8;

    let mut edid = [0; BLOCK];
    edid[..8].copy_from_slice(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
    edid[8..10].copy_from_slice(&[0x06, 0xCD]); // "AVM"
    edid[10] = 1; // Product
    edid[17] = 36; // Made in 2026
    edid[18..20].copy_from_slice(&[1, 4]); // Version
    edid[20] = 0xA5; // Digital, 8 bits per colour
    edid[21..23].copy_from_slice(&[width_mm, height_mm].map(|mm| (mm / 10).min(255) as u8));
    edid[23] = 120; // Gamma 2.2
    edid[24] = 0x06; // sRGB, and the first timing is the best one
    let colours = [0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]; // sRGB
    edid[25..35].copy_from_slice(&colours);
    if width >= 1024 && height >= 768 {
        edid[35..37].copy_from_slice(&[0x21, 0x08]); // 640x480, 800x600 and 1024x768 also work
    }
    edid[38..54].fill(1); // No other timings
    let sync = [48, 32, 3 << 4 | 5, 0]; // Offset and width across, both down, their high bits
    edid[54..72].copy_from_slice(&[
        low(clock),
        low(clock >> 8),
        low(width),
        low(h_blank),
        high(width, h_blank),
        low(height),
        low(v_blank),
        high(height, v_blank),
        sync[0],
        sync[1],
        sync[2],
        sync[3],
        low(width_mm),
        low(height_mm),
        high(width_mm, height_mm),
        0,
        0,
        0x1E, // Separate sync signals
    ]);
    edid[72..90].copy_from_slice(b"\0\0\0\xFC\0AetherVM\n    ");
    edid[93] = 0x10; // Unused
    edid[111] = 0x10;
    edid[127] = edid.iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
    Some(edid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_the_size() {
        for (width, height) in [(1280u32, 800u32), (320, 320), (3840, 2160)] {
            let edid = describe(width, height).unwrap();
            assert_eq!(edid.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)), 0);
            let read = |low: usize, high: usize| edid[low] as u32 | (edid[high] as u32 >> 4) << 8;
            assert_eq!((read(56, 58), read(59, 61)), (width, height));
        }
        assert!(describe(4096, 2160).is_none());
    }
}
