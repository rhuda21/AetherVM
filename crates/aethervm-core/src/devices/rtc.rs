use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetSystemTime;

const INDEX_PORT: u16 = 0x70;
const DATA_PORT: u16 = 0x71;

/// Read-only CMOS real-time clock showing the host's time in UTC.
#[derive(Default)]
pub struct Rtc {
    index: u8,
}

impl Rtc {
    pub fn claims_port(port: u16) -> bool {
        port == INDEX_PORT || port == DATA_PORT
    }

    pub fn io_write(&mut self, port: u16, val: u8) {
        if port == INDEX_PORT {
            self.index = val & 0x7F; // Bit 7 is the NMI mask
        }
    }

    pub fn io_read(&self, port: u16) -> u8 {
        if port == INDEX_PORT {
            return 0xFF; // Write-only
        }
        register(self.index, &unsafe { GetSystemTime() })
    }
}

fn register(index: u8, now: &SYSTEMTIME) -> u8 {
    let val = match index {
        0x00 => now.wSecond,
        0x02 => now.wMinute,
        0x04 => now.wHour,
        0x06 => now.wDayOfWeek + 1,
        0x07 => now.wDay,
        0x08 => now.wMonth,
        0x09 => now.wYear % 100,
        0x32 => now.wYear / 100,
        0x0A => 0x26, // 32.768 kHz time base, no update in progress
        0x0B => 0x02, // 24-hour clock, BCD values
        0x0D => 0x80, // Battery good
        _ => 0,
    } as u8;
    let is_time = matches!(index, 0x00..=0x09 | 0x32);
    if is_time { (val / 10) << 4 | val % 10 } else { val }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_bcd_and_status_is_not() {
        let now = SYSTEMTIME { wYear: 2026, wMonth: 12, wDay: 9, wHour: 23, ..Default::default() };
        let read = |index| register(index, &now);
        assert_eq!([read(0x32), read(0x09), read(0x08), read(0x07)], [0x20, 0x26, 0x12, 0x09]);
        assert_eq!([read(0x04), read(0x0A), read(0x0D)], [0x23, 0x26, 0x80]);
    }
}
