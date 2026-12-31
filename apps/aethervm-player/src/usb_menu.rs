//! Real USB devices of this computer in the menu of a virtual machine.

use crate::dialog;
use crate::machines::{Config, Start};
use aethervm_core::{HostUsbDevice, UsbId, UsbPort, UsbVersion, usb_devices, usb_program};
use std::sync::Mutex;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{SE_ERR_ACCESSDENIED, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};
use windows::core::{HSTRING, w};

/// Windows does not tell the name of a device while a machine has it, so it is kept here.
static NAMES: Mutex<Vec<(UsbId, String)>> = Mutex::new(Vec::new());

/// What the menu shows.
#[derive(Debug, PartialEq)]
pub enum UsbState {
    /// The machine's USB controller is too old.
    TooOld,
    /// usbipd-win is not installed.
    NoProgram,
    Devices {
        devices: Vec<UsbLine>,
        /// Whether a change is noticed at once, and not only at the next start
        changes_now: bool,
    },
}

#[derive(Debug, PartialEq)]
pub struct UsbLine {
    pub id: UsbId,
    pub text: String,
    /// Whether the machine has it, or gets it as soon as it is there
    pub is_on: bool,
}

pub fn state(config: &Config, port: Option<&UsbPort>) -> UsbState {
    let usual = if config.start == Start::Bios { UsbVersion::Usb1 } else { UsbVersion::Usb3 };
    if port.is_none() && config.usb.unwrap_or(usual) != UsbVersion::Usb3 {
        return UsbState::TooOld;
    }
    let chosen = match port {
        Some(port) => port.device(),
        None => config.usb_device.map(|id| (id, true)),
    };
    match find_devices() {
        None if chosen.is_none() => UsbState::NoProgram,
        devices => UsbState::Devices {
            devices: lines(devices.unwrap_or_default(), chosen),
            changes_now: port.is_some(),
        },
    }
}

fn lines(devices: Vec<HostUsbDevice>, chosen: Option<(UsbId, bool)>) -> Vec<UsbLine> {
    let mut ids: Vec<UsbId> = devices.into_iter().map(|device| device.id).collect();
    if let Some((id, _)) = chosen.filter(|chosen| !ids.contains(&chosen.0)) {
        ids.insert(0, id);
    }
    let line = |id| {
        let is_on = chosen.is_some_and(|chosen| chosen.0 == id);
        let waits = chosen == Some((id, false));
        let text = if waits { format!("{} (not there yet)", name(id)) } else { name(id) };
        UsbLine { id, text, is_on }
    };
    ids.into_iter().map(line).collect()
}

/// The devices of this computer, whose names are remembered.
fn find_devices() -> Option<Vec<HostUsbDevice>> {
    let devices = usb_devices()?;
    let mut names = NAMES.lock().unwrap();
    for device in &devices {
        if let Some(name) = &device.name {
            names.retain(|known| known.0 != device.id);
            names.push((device.id, name.clone()));
        }
    }
    Some(devices)
}

/// What to call a device
pub fn name(id: UsbId) -> String {
    let names = NAMES.lock().unwrap();
    let known = names.iter().find(|known| known.0 == id).map(|known| known.1.clone());
    known.unwrap_or_else(|| format!("USB device {id}"))
}

/// Gives the port the device of the settings. Its name has to be looked up before.
pub fn connect(port: &UsbPort, device: UsbId) {
    find_devices();
    port.choose(Some(device));
}

/// Asks whether the machine may have a device, and lets Windows share it if that is new. Returns
/// whether it may.
pub fn allow(window: HWND, machine: &str, id: UsbId) -> Result<bool, String> {
    let devices = find_devices().unwrap_or_default();
    if devices.iter().any(|device| device.id == id && device.is_shared) {
        return Ok(true);
    }
    let Some(program) = usb_program() else {
        return Err("usbipd-win is not installed.".into());
    };
    let title = format!("Let {machine} use {}?", name(id));
    let text = "Windows cannot use it while the machine has it, so close its files first. Do not \
                choose a keyboard or mouse that you need.\n\nWindows asks for permission to share \
                it. That is only needed once for each device. usbipd-win may also offer a shared \
                device to other computers in your network.";
    if !dialog::ask(window, &title, text, "Share and connect") {
        return Ok(false);
    }
    let options = HSTRING::from(format!("bind --hardware-id {id}"));
    let program = HSTRING::from(program.as_path());
    let result = unsafe { ShellExecuteW(window, w!("runas"), &program, &options, None, SW_HIDE) };
    match result.0 as u32 {
        SE_ERR_ACCESSDENIED => Ok(false), // The user has said no.
        code if code <= 32 => Err(format!("The device cannot be shared.\n\nWindows error {code}.")),
        _ => Ok(true),
    }
}

/// Asks before a device is taken away from the machine.
pub fn may_remove(window: HWND, machine: &str, id: UsbId) -> bool {
    let title = format!("Take {} away from {machine}?", name(id));
    let text = "If it is a stick or a disk, eject it in the machine first. Otherwise files on it \
                may be damaged.";
    dialog::ask(window, &title, text, "Disconnect")
}

/// Tells what is missing, and shows where to get it if the user wants.
pub fn offer_program(window: HWND) {
    let text = "Machines get USB devices through usbipd-win, a free program that is not part of \
                AetherVM. Install it, then open this menu again.";
    if dialog::ask(window, "USB devices need usbipd-win", text, "Open its website") {
        let page = w!("https://github.com/dorssel/usbipd-win/releases");
        unsafe { ShellExecuteW(window, w!("open"), page, None, None, SW_SHOWNORMAL) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_has_the_chosen_device_even_if_it_is_gone() {
        let id = |product| UsbId { vendor: 0xFFFF, product };
        let device = HostUsbDevice { id: id(1), name: None, is_shared: false };
        let line = |id, text: &str, is_on| UsbLine { id, text: text.into(), is_on };
        let other = line(id(1), "USB device ffff:0001", false);
        assert_eq!(lines(vec![device.clone()], None), [other]);
        let waiting = line(id(2), "USB device ffff:0002 (not there yet)", true);
        assert_eq!(lines(vec![device.clone()], Some((id(2), false)))[0], waiting);
        let connected = line(id(1), "USB device ffff:0001", true);
        assert_eq!(lines(vec![device], Some((id(1), true))), [connected]);
    }

    #[test]
    fn old_controllers_have_no_real_devices() {
        let config = Config { start: Start::Bios, ..Config::default() };
        assert_eq!(state(&config, None), UsbState::TooOld);
        let config = Config { usb: Some(UsbVersion::Usb1), ..Config::default() };
        assert_eq!(state(&config, None), UsbState::TooOld);
    }
}
