//! Stock-loader serial rules for the large Capsula only.

/// Does the serial alone identify a first-generation speaker?
pub fn is_first_generation(serial: &str) -> bool {
    !serial.chars().take(4).all(|c| c.is_ascii_digit())
}

/// 01 = Capsula, 0 = board revision, fourth digit = colour. All colours
/// use Capsule-14. This fallback applies only after a failed loader start.
pub(crate) fn is_revision_zero(serial: &str) -> bool {
    serial.starts_with("010")
}
