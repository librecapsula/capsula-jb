//! Linux USB gadget of the A113X Mini. Keep it separate from detection
//! of the download interface, which is the only one we may open for IO.

use crate::{Error, Result};
use nusb::{DeviceId, MaybeFuture};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const ADB_USB_ID: (u16, u16) = (0x18d1, 0x4e26);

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

fn matching_device<T>(gadgets: Vec<(T, String)>, expected_serial: &str) -> Option<T> {
    gadgets
        .into_iter()
        .find_map(|(id, serial)| serial.eq_ignore_ascii_case(expected_serial).then_some(id))
}

/// A new USB instance restarts the interval even if it replaced the old
/// one between polls. Missing devices and failed scans break continuity.
pub fn wait_gadget_stable(
    expected_serial: &str,
    stable: Duration,
    timeout: Option<Duration>,
) -> Result<()> {
    let start = Instant::now();
    wait_with(
        stable,
        timeout,
        || {
            let current = match adb_gadgets() {
                Ok(devices) => matching_device(devices, expected_serial),
                Err(e) => {
                    log::debug!("перечисление USB не удалось ({e})");
                    None
                }
            };
            (start.elapsed(), current)
        },
        std::thread::sleep,
    )
}

fn wait_with<T: Eq>(
    stable: Duration,
    timeout: Option<Duration>,
    mut poll: impl FnMut() -> (Duration, Option<T>),
    sleep: impl Fn(Duration),
) -> Result<()> {
    let mut seen = None;
    loop {
        let (now, current) = poll();
        if timeout.is_some_and(|limit| now >= limit) {
            return Err(Error::DeviceNotFound);
        }
        match (current, &seen) {
            (Some(id), Some((previous, since))) if &id == previous => {
                if now - *since >= stable {
                    return Ok(());
                }
            }
            (Some(id), _) => {
                log::info!("USB: появился ADB-гаджет колонки (18d1:4e26)");
                seen = Some((id, now));
            }
            (None, Some(_)) => {
                log::warn!("USB: ADB-гаджет пропал, жду повторного подключения");
                seen = None;
            }
            (None, None) => {}
        }
        sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_connected_speaker_matches() {
        let serial = "ABCDEF0123456789";
        assert_eq!(matching_device(vec![(1, "other".into())], serial), None);
        assert_eq!(matching_device(vec![(1, String::new())], serial), None);
        assert_eq!(
            matching_device(
                vec![(1, "other".into()), (2, serial.to_lowercase())],
                serial
            ),
            Some(2)
        );
    }

    #[test]
    fn a_blink_and_a_new_usb_instance_restart_the_full_interval() {
        let mut polls = [
            (0, None),
            (1, Some(1)),
            (10, None),
            (11, Some(2)),
            (20, Some(3)),
            (29, Some(3)),
            (30, Some(3)),
        ]
        .into_iter();
        wait_with(
            Duration::from_secs(10),
            None,
            || {
                let (time, id) = polls.next().unwrap();
                (Duration::from_secs(time), id)
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(polls.len(), 0);
    }

    #[test]
    fn timeout_includes_time_spent_waiting_for_stability() {
        let mut polls = [(0, None), (2, Some(1)), (10, Some(1))].into_iter();
        let result = wait_with(
            Duration::from_secs(10),
            Some(Duration::from_secs(10)),
            || {
                let (time, id) = polls.next().unwrap();
                (Duration::from_secs(time), id)
            },
            |_| {},
        );
        assert!(matches!(result, Err(Error::DeviceNotFound)));
    }
}
