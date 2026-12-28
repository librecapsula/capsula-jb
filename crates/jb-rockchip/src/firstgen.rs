//! First-generation ("gift") column detection.
//!
//! These units ship a locked BootROM (`secure:yes` with first-generation
//! keys): it silently refuses our usbplug, so the RAM-loader backup flow
//! is impossible on them. What they DO expose in download mode is the
//! stock u-boot rockusb loader (2207:330d) — enough to flash userdata
//! directly.
//!
//! Recognition: the USB serial of the stock u-boot personas. Regular
//! columns carry the chip UID, which starts with four digits
//! ("01139EB3613ABD80"); gift units have a random-looking hex string
//! ("e5fe5a07c23ce39a").

/// Is this USB serial a first-generation column?
pub fn is_first_generation(serial: &str) -> bool {
    // TEST-ONLY bypass: with CAPSULA_JB_TEST_IGNORE_FIRSTGEN set the
    // serial rule reports "regular" at every call site (the bring_up
    // early exit, the degraded-flow notice, the identity flag), so the
    // flow really attempts the MaskROM round-trip and the usbplug
    // download and exercises the loader-failure handling end to end.
    if std::env::var_os("CAPSULA_JB_TEST_IGNORE_FIRSTGEN").is_some() {
        return false;
    }
    !serial.chars().take(4).all(|c| c.is_ascii_digit())
}
