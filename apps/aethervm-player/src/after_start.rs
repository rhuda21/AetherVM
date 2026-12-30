//! Sets up what Android only lets us change while it runs.

use crate::adb::{self, Adb};
use crate::phone::{self, Phone};
use crate::pointer;
use aethervm_core::GuestNetwork;
use std::sync::Arc;
use std::time::Duration;
use std::{io, thread};

const RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// How often to try, as Android may still be starting.
const TRIES: u32 = 90;

/// There is no Bluetooth. Android would start it again and again, and it would crash each time.
/// Android remembers that it is off, but the user can turn it on.
const DISABLE_BLUETOOTH: &str = "cmd bluetooth_manager disable";

/// Does the setup on a new thread as soon as Android has started.
pub fn set_up(phone: Option<&'static Phone>, network: Arc<GuestNetwork>) {
    thread::spawn(move || {
        let script = script(phone);
        for _ in 0..TRIES {
            let result = (network.connect(adb::PORT).and_then(Adb::connect))
                .and_then(|mut adb| adb.run(&script, io::empty(), 0, |_| ()));
            if result.is_ok_and(|output| output.trim().ends_with("done")) {
                return;
            }
            thread::sleep(RETRY_INTERVAL);
        }
    });
}

fn script(phone: Option<&Phone>) -> String {
    let name = phone::name_script(phone);
    let mouse = pointer::SETUP;
    format!(
        "[ \"$(getprop sys.boot_completed)\" = 1 ] || exit; \
         {DISABLE_BLUETOOTH} && {mouse} && {{ {name}; }} && echo done"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_set_up_after_the_start() {
        let script = script(Phone::find("Xiaomi 15"));
        let places = ["boot_completed", DISABLE_BLUETOOTH, pointer::SETUP, "device_name", "echo done"];
        let found = places.map(|part| script.find(part).unwrap());
        assert!(found.is_sorted());
    }
}
