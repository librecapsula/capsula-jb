//! Read-only ADB diagnostics for a freshly rebooted speaker.
//! Both platforms install the same adbd and the same /etc/jailbreak marker.

mod shell;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use nusb::DeviceInfo;
use rsadb::host::{DeviceEntry, HostClient};
use rsadb::transport::usb;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(200);

/// The loader and Linux gadget have different USB IDs. Mini preserves
/// its serial. Rockchip can report a different serial from devinfo.
pub enum Target<'a> {
    Serial {
        expected: &'a str,
        fallback_port: Option<(&'a str, &'a [u8])>,
    },
    Port {
        bus: &'a str,
        path: &'a [u8],
        loader_serial: &'a str,
    },
}

impl Target<'_> {
    fn matches(&self, serial: Option<&str>, bus_id: &str, port: &[u8], only_gadget: bool) -> bool {
        let same_port = |(bus, path): (&str, &[u8])| {
            !bus.is_empty() && !path.is_empty() && bus == bus_id && path == port
        };
        match self {
            Self::Serial {
                expected,
                fallback_port,
            } => match serial {
                Some(s) => !s.is_empty() && s.eq_ignore_ascii_case(expected),
                None => cfg!(windows) && only_gadget && fallback_port.is_some_and(same_port),
            },
            Self::Port { bus, path, .. } => same_port((bus, path)),
        }
    }

    // Called after the USB target has matched for the entire stability window.
    // A Windows hub can fail to return iSerialNumber while adb owns WinUSB.
    // Never override a readable gadget serial or guess between two speakers.
    fn server_candidate<'a>(&'a self, usb: Option<&'a str>, only_gadget: bool) -> Option<&'a str> {
        let serial = match usb {
            Some(serial) => serial,
            None if cfg!(windows) && only_gadget => match self {
                Self::Port { loader_serial, .. } => loader_serial,
                Self::Serial {
                    expected,
                    fallback_port: Some(_),
                } => expected,
                Self::Serial {
                    fallback_port: None,
                    ..
                } => return None,
            },
            _ => return None,
        };
        (!serial.trim_matches('0').is_empty()
            && !serial.contains(':')
            && !serial.eq_ignore_ascii_case("0123456789ABCDEF"))
        .then_some(serial)
    }
}

/// Runs on the session worker, never on the UI thread. Even when the initial
/// loader wait is unlimited, a missing ADB driver must not hang a finished flash.
pub fn check(
    usb_id: (u16, u16),
    target: Target<'_>,
    stable: Duration,
    marker: &str,
) -> Result<Option<Ipv4Addr>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let gadget = wait_stable(stable, async || find(usb_id, &target).await).await?;
        timeout(Duration::from_secs(15), probe(gadget, &target, marker))
            .await
            .context("Колонка не ответила вовремя.")?
    });
    runtime.shutdown_timeout(Duration::from_millis(250));
    result
}

struct Gadget {
    info: DeviceInfo,
    // Keep the result of the same read that passed the identity check.
    serial: Option<String>,
    only_gadget: bool,
}

async fn find(usb_id: (u16, u16), target: &Target<'_>) -> Option<(nusb::DeviceId, Gadget)> {
    let mut found = None;
    let devices: Vec<_> = nusb::list_devices()
        .await
        .ok()?
        .filter(|d| (d.vendor_id(), d.product_id()) == usb_id)
        .collect();
    let only_gadget = devices.len() == 1;
    for info in devices {
        let serial = match target {
            Target::Serial { .. } => info
                .get_serial_number_string()
                .await
                .ok()
                .flatten()
                .filter(|s| !s.is_empty()),
            Target::Port { .. } => None,
        };
        if target.matches(
            serial.as_deref(),
            info.bus_id(),
            info.port_chain(),
            only_gadget,
        ) {
            if found.is_some() {
                return None; // Never pick the first of two ambiguous devices.
            }
            found = Some((
                info.id(),
                Gadget {
                    info,
                    serial,
                    only_gadget,
                },
            ));
        }
    }
    found
}

// A stock boot can briefly enumerate without adbd. Restart the full interval
// on a failed scan, disappearance, or replacement of the actual USB instance.
async fn wait_stable<T: Eq, D>(
    stable: Duration,
    mut poll: impl AsyncFnMut() -> Option<(T, D)>,
) -> Result<D> {
    timeout(BOOT_TIMEOUT, async {
        let mut seen = None;
        loop {
            match (poll().await, &seen) {
                (Some((id, device)), Some((previous, since))) if &id == previous => {
                    if Instant::now() - *since >= stable {
                        return device;
                    }
                }
                (Some((id, _)), _) => seen = Some((id, Instant::now())),
                (None, _) => seen = None,
            }
            sleep(POLL).await;
        }
    })
    .await
    .context("Колонка не появилась на USB или связь прервалась. Проверьте питание и кабель.")
}

fn server_serial<'a>(devices: &'a [DeviceEntry], serial: &str) -> Option<&'a str> {
    let mut matching = devices
        .iter()
        .filter(|d| d.serial.eq_ignore_ascii_case(serial));
    let entry = matching.next()?;
    (matching.next().is_none() && entry.state == "device").then_some(&entry.serial)
}

async fn probe(gadget: Gadget, target: &Target<'_>, marker: &str) -> Result<Option<Ipv4Addr>> {
    // An existing adb server may already own the interface. Use only its
    // entry for the selected USB serial. Never start, stop or restart it.
    let info = gadget.info;
    let usb = match target {
        Target::Serial { .. } => gadget.serial,
        Target::Port { .. } => info.get_serial_number_string().await.ok().flatten(),
    };
    if let Some(serial) = target.server_candidate(usb.as_deref(), gadget.only_gadget) {
        let host = HostClient::local();
        if let Ok(Ok(devices)) = timeout(Duration::from_millis(500), host.devices()).await
            && let Some(s) = server_serial(&devices, serial)
        {
            return shell::check(&host.device(s), marker).await;
        }
    }

    // Other Android devices use Mini's VID/PID. A port alone never grants
    // permission to claim their ADB interface.
    ensure!(
        !matches!(target, Target::Serial { .. }) || usb.is_some(),
        "Windows не вернула серийный номер Mini, а ADB-сервер не подтвердил устройство."
    );
    let number = adb_interface(&info).await?;
    let usb = usb::open(&usb::UsbDeviceInfo::from_parts(info, number))
        .await
        .context("Интерфейс ADB занят или нет доступа к USB. Проверьте драйвер и права доступа.")?;
    let session = shell::connect(usb)
        .await
        .context("Не удалось установить соединение с adbd.")?;
    shell::check(&session, marker).await
}

async fn adb_interface(info: &DeviceInfo) -> Result<u8> {
    if let Some(number) = usb::adb_interface(info) {
        return Ok(number);
    }
    // Windows omits the interface summary when a single WinUSB driver
    // owns the device. Read the actual descriptors before claiming anything.
    let device = info
        .open()
        .await
        .context("Нет доступа к USB. Проверьте драйвер и права доступа.")?;
    let config = device.active_configuration()?;
    let mut matches = config.interface_alt_settings().filter(|i| {
        (i.class(), i.subclass(), i.protocol())
            == (usb::ADB_CLASS, usb::ADB_SUBCLASS, usb::ADB_PROTOCOL)
    });
    let iface = matches.next().context("У колонки нет интерфейса ADB.")?;
    ensure!(
        matches.next().is_none(),
        "Найдено несколько интерфейсов ADB."
    );
    Ok(iface.interface_number())
}
