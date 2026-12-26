//! The phones Android can report itself as. Some games unlock high frame rates or better graphics
//! by the phone's name.

use crate::adb::{self, Adb};
use aethervm_core::GuestNetwork;
use std::sync::Arc;
use std::time::Duration;
use std::{io, thread};

const RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// How often to try, as Android may still be starting.
const TRIES: u32 = 90;

#[derive(Debug, PartialEq)]
pub struct Phone {
    pub name: &'static str,
    brand: &'static str,
    manufacturer: &'static str,
    device: &'static str,
    model: &'static str,
    chip: &'static Chip,
}

#[derive(Debug, PartialEq)]
struct Chip {
    manufacturer: &'static str,
    model: &'static str,
    /// The main board of phones with this chip. `None` if it is called like the phone.
    board: Option<&'static str>,
}

static SNAPDRAGON_8_GEN_3: Chip =
    Chip { manufacturer: "QTI", model: "SM8650", board: Some("pineapple") };
static SNAPDRAGON_8_ELITE: Chip =
    Chip { manufacturer: "QTI", model: "SM8750", board: Some("sun") };
static TENSOR_G4: Chip = Chip { manufacturer: "Google", model: "Tensor G4", board: None };
static TENSOR_G5: Chip = Chip { manufacturer: "Google", model: "Tensor G5", board: None };

const fn phone(
    name: &'static str,
    [brand, manufacturer]: [&'static str; 2],
    device: &'static str,
    model: &'static str,
    chip: &'static Chip,
) -> Phone {
    Phone { name, brand, manufacturer, device, model, chip }
}

/// The devices and models are those in Google's list of supported devices.
pub static PHONES: [Phone; 7] = [
    phone("Galaxy S25 Ultra", ["samsung", "samsung"], "pa3q", "SM-S938B", &SNAPDRAGON_8_ELITE),
    phone("Galaxy S24 Ultra", ["samsung", "samsung"], "e3q", "SM-S928B", &SNAPDRAGON_8_GEN_3),
    phone("Pixel 10 Pro", ["google", "Google"], "blazer", "Pixel 10 Pro", &TENSOR_G5),
    phone("Pixel 9 Pro", ["google", "Google"], "caiman", "Pixel 9 Pro", &TENSOR_G4),
    phone("OnePlus 13", ["OnePlus", "OnePlus"], "OP5D55L1", "CPH2653", &SNAPDRAGON_8_ELITE),
    phone("Xiaomi 15", ["Xiaomi", "Xiaomi"], "dada", "24129PN74G", &SNAPDRAGON_8_ELITE),
    phone("ROG Phone 9", ["asus", "asus"], "ASUSAI2501", "ASUSAI2501A", &SNAPDRAGON_8_ELITE),
];

impl Phone {
    pub fn find(name: &str) -> Option<&'static Self> {
        PHONES.iter().find(|phone| phone.name == name)
    }

    /// The system properties that apps read. Android fills them in from its image only if nothing
    /// has set them. Those of the single partitions stay, as they describe the image.
    pub fn properties(&self) -> String {
        let Self { brand, manufacturer, device, model, chip, .. } = self;
        let board = chip.board.unwrap_or(device);
        format!(
            "ro.product.brand={brand}\n\
             ro.product.manufacturer={manufacturer}\n\
             ro.product.device={device}\n\
             ro.product.name={device}\n\
             ro.product.model={model}\n\
             ro.product.board={board}\n\
             ro.soc.manufacturer={}\n\
             ro.soc.model={}\n",
            chip.manufacturer, chip.model
        )
    }
}

/// Gives Android the name of the phone, on a new thread. Android keeps this name since its first
/// start. One that the user chose stays.
pub fn update_name(phone: Option<&'static Phone>, network: Arc<GuestNetwork>) {
    thread::spawn(move || {
        let script = name_script(phone);
        for _ in 0..TRIES {
            let result = (network.connect(adb::PORT).and_then(Adb::connect))
                .and_then(|mut adb| adb.run(&script, io::empty(), 0, |_| ()));
            if result.is_ok_and(|output| output.trim() == "done") {
                return;
            }
            thread::sleep(RETRY_INTERVAL);
        }
    });
}

fn name_script(phone: Option<&Phone>) -> String {
    let ours: Vec<_> = PHONES.iter().map(|phone| format!("\"{}\"", phone.name)).collect();
    let name = phone.map_or("$own", |phone| phone.name);
    format!(
        "[ \"$(getprop sys.boot_completed)\" = 1 ] || exit; \
         own=$(getprop ro.product.vendor.model); \
         case \"$(settings get global device_name)\" in \"$own\"|{}) \
         settings put global device_name \"{name}\";; esac; echo done",
        ours.join("|")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_become_properties() {
        for phone in &PHONES {
            assert_eq!(Phone::find(phone.name), Some(phone));
            assert_eq!(phone.properties().lines().count(), 8);
        }
        let properties = PHONES[3].properties();
        assert!(properties.contains("ro.product.model=Pixel 9 Pro\n"));
        assert_eq!(Phone::find("Nokia 3310"), None);
    }

    #[test]
    fn only_known_names_are_replaced() {
        let script = name_script(Phone::find("Xiaomi 15"));
        assert!(script.contains("in \"$own\"|\"Galaxy S25 Ultra\"|"));
        assert!(script.contains("put global device_name \"Xiaomi 15\";;"));
        assert!(name_script(None).contains("put global device_name \"$own\";;"));
    }
}
