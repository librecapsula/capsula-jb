//! First-generation ("gift") column detection and batch 0100.
//!
//! Gift speakers have a locked BootROM and only expose the stock u-boot
//! rockusb loader (2207:330d). Some batch 0100 speakers also reject UsbPlug.
//!
//! Recognition: the USB serial of the stock u-boot personas. Regular
//! columns carry the chip UID, which starts with four digits
//! ("01139EB3613ABD80"); gift units have a random-looking hex string
//! ("e5fe5a07c23ce39a").

/// Does the serial alone identify a first-generation speaker?
pub fn is_first_generation(serial: &str) -> bool {
    !serial.chars().take(4).all(|c| c.is_ascii_digit())
}

/// Batch 0100 also uses Capsule-14. Always try UsbPlug first: only speakers
/// that need the stock loader should follow the first-generation flow.
pub(crate) fn is_batch_0100(serial: &str) -> bool {
    serial.starts_with("0100")
}
