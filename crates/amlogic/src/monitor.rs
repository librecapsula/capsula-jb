//! Linux USB gadget of the A113X Mini. Keep it separate from detection
//! of the download interface, which is the only one we may open for IO.

use crate::Result;
use nusb::{DeviceId, MaybeFuture};

pub const ADB_USB_ID: (u16, u16) = (0x18d1, 0x4e26);

/// This VID/PID is also used by other Android devices. The Mini exports
/// the same serial number via U-Boot and USB. Never claim the ADB interface.
pub fn adb_gadgets() -> Result<Vec<(DeviceId, String)>> {
    let mut gadgets = Vec::new();
    for dev in nusb::list_devices().wait()? {
        if (dev.vendor_id(), dev.product_id()) == ADB_USB_ID {
            match dev.get_serial_number_string().wait() {
                Ok(Some(serial)) if !serial.is_empty() => gadgets.push((dev.id(), serial)),
                Ok(_) => {}
                Err(e) => log::debug!("18d1:4e26: не удалось прочитать серийный номер: {e}"),
            }
        }
    }
    Ok(gadgets)
}
