//! The USB devices that are plugged into this computer.

use crate::devices::usb_ip::{self, UsbId};
use std::path::{Path, PathBuf};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_CompatibleIds, DEVPKEY_Device_DeviceDesc,
    DEVPROPTYPE,
};
use windows::Win32::Devices::Properties::DEVPROPKEY;
use windows::core::{HSTRING, PCWSTR, w};

#[derive(Clone, Debug, PartialEq)]
pub struct HostUsbDevice {
    pub id: UsbId,
    /// Not known while a machine has the device
    pub name: Option<String>,
    /// Whether usbipd-win may give it away
    pub is_shared: bool,
}

/// The program of usbipd-win, if it is installed
pub fn usb_program() -> Option<PathBuf> {
    let usual = std::env::var_os("ProgramFiles").map(|folder| Path::new(&folder).join("usbipd-win"));
    let others = std::env::var_os("PATH").unwrap_or_default();
    let mut folders = usual.into_iter().chain(std::env::split_paths(&others));
    folders.find_map(|folder| Some(folder.join("usbipd.exe")).filter(|file| file.is_file()))
}

/// All devices except hubs, or `None` if usbipd-win is missing.
pub fn usb_devices() -> Option<Vec<HostUsbDevice>> {
    usb_program()?;
    let shared = usb_ip::shared_devices(usb_ip::SERVER).unwrap_or_default();
    Some(merge(plugged_in(), &shared))
}

fn merge(plugged_in: Vec<(UsbId, String)>, shared: &[UsbId]) -> Vec<HostUsbDevice> {
    let named = plugged_in.into_iter().map(|(id, name)| (id, Some(name)));
    let mut devices: Vec<HostUsbDevice> = Vec::new();
    for (id, name) in named.chain(shared.iter().map(|&id| (id, None))) {
        if devices.iter().all(|known| known.id != id) {
            devices.push(HostUsbDevice { id, name, is_shared: shared.contains(&id) });
        }
    }
    devices
}

/// The devices that Windows uses itself, with their names
fn plugged_in() -> Vec<(UsbId, String)> {
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut size = 0;
    let mut list = Vec::new();
    unsafe {
        if CM_Get_Device_ID_List_SizeW(&mut size, w!("USB"), flags) != CR_SUCCESS {
            return Vec::new();
        }
        list.resize(size as usize, 0);
        if CM_Get_Device_ID_ListW(w!("USB"), &mut list, flags) != CR_SUCCESS {
            return Vec::new();
        }
    }
    let paths = list.split(|&unit| unit == 0).map(String::from_utf16_lossy);
    paths.filter_map(|path| Some((id_of(&path)?, name_of(&path)?))).collect()
}

/// The number in a path like `USB\VID_0951&PID_1666\0123`. Parts of a device have none, and neither
/// has what stands for a device that was given away.
fn id_of(path: &str) -> Option<UsbId> {
    const GIVEN_AWAY: UsbId = UsbId { vendor: 0x80EE, product: 0xCAFE };
    let numbers = path.split('\\').nth(1)?.strip_prefix("VID_")?;
    let id = UsbId::parse(&numbers.replace("&PID_", ":"))?;
    (id != GIVEN_AWAY).then_some(id)
}

/// The name of a device, or `None` for hubs.
fn name_of(path: &str) -> Option<String> {
    let mut device = 0;
    let path = HSTRING::from(path);
    let found = unsafe {
        CM_Locate_DevNodeW(&mut device, PCWSTR(path.as_ptr()), CM_LOCATE_DEVNODE_NORMAL)
    };
    if found != CR_SUCCESS {
        return None;
    }
    let kinds = property(device, &DEVPKEY_Device_CompatibleIds).unwrap_or_default();
    if kinds.contains("Class_09") {
        return None;
    }
    let first = |text: String| text.split('\0').next().unwrap_or_default().trim().to_string();
    let names = [&DEVPKEY_Device_BusReportedDeviceDesc, &DEVPKEY_Device_DeviceDesc];
    let mut names = names.into_iter().filter_map(|key| property(device, key)).map(first);
    Some(names.find(|name| !name.is_empty()).unwrap_or("USB device".into()))
}

fn property(device: u32, key: &DEVPROPKEY) -> Option<String> {
    let mut units = [0u16; 1024];
    let mut size = size_of_val(&units) as u32;
    let mut kind = DEVPROPTYPE::default();
    let data = Some(units.as_mut_ptr() as *mut u8);
    let result = unsafe { CM_Get_DevNode_PropertyW(device, key, &mut kind, data, &mut size, 0) };
    (result == CR_SUCCESS).then(|| String::from_utf16_lossy(&units[..size as usize / 2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_devices_by_their_path() {
        let stick = UsbId { vendor: 0x0951, product: 0x1666 };
        assert_eq!(id_of(r"USB\VID_0951&PID_1666\60A44C"), Some(stick));
        for other in [
            r"USB\VID_0951&PID_1666&MI_01\6&1",
            r"USB\ROOT_HUB30\4&1",
            r"USB\VID_80EE&PID_CAFE\1",
            "",
        ] {
            assert_eq!(id_of(other), None);
        }
        let other = UsbId { vendor: 1, product: 2 };
        let devices = merge(vec![(stick, "Stick".into()), (stick, "Stick".into())], &[other, stick]);
        let device = |id, name: Option<&str>| HostUsbDevice {
            id,
            name: name.map(String::from),
            is_shared: true,
        };
        assert_eq!(devices, [device(stick, Some("Stick")), device(other, None)]);
    }

    #[test]
    fn windows_can_be_asked() {
        plugged_in(); // Whatever there is
    }
}
