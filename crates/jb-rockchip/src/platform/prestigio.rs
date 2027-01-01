//! Read-only inspection of the stock Loader. The RK3308 USB ID and GPT are
//! shared with Capsula. Only devinfo can confirm the selected platform.
use super::{Format, Identity, Model, device_error};
use crate::firmware::{partition, read_devinfo, read_partition, read_slot};
use crate::gpt::LBA_SIZE;
use crate::session::{Bus, is_identifying, read_gpt};
use anyhow::{Context, Result, ensure};
use jb_core::backend::LoaderInfo;
use jb_core::firmware::{FirmwareInfo, MAX_SYSTEM_SIZE};
use jb_core::ota::Package;
use jb_core::progress::ProgressFn;
use rockusb::{DeviceMode, LoaderSession, Transport};

const MODEL: Model = Model::PrestigioSmartvoice;

pub(super) const FORMAT: Format = Format {
    model: MODEL,
    check_incomplete: crate::inventory::check_incomplete,
    inspect: |entry, serial| crate::inventory::inspect_for(MODEL, entry, serial),
    verify: |entry| {
        crate::inventory::inspect_for(MODEL, entry, &entry.manifest.serial)?;
        Ok(entry.verify()?)
    },
};

pub(super) fn connect<B: Bus>(bus: &mut B) -> Result<(Identity, LoaderSession<B::T>)> {
    let serial = bus.loader_serial().unwrap_or_default();
    let serial = serial.trim();
    ensure!(
        is_identifying(serial),
        "Loader не сообщил серийный номер. Проверьте USB-подключение."
    );
    let mut reader = bus
        .open_loader(DeviceMode::Loader)
        .map_err(device_error)
        .context("Не удалось открыть USB-интерфейс штатного Loader")?;
    reader.ready().map_err(device_error).context(
        "USB-интерфейс открыт, но штатный Loader не подтвердил готовность (TEST_UNIT_READY)",
    )?;
    let identity = Identity {
        model: MODEL,
        serial: serial.to_owned(),
        firstgen: false,
        restricted_loader: true,
    };
    Ok((identity, reader))
}

pub(super) fn inspect<T: Transport>(
    reader: &mut LoaderSession<T>,
    progress: ProgressFn,
) -> Result<LoaderInfo> {
    let (gpt, _) = read_gpt(reader, progress).map_err(device_error)?;
    let mut read = |lba, buf: &mut [u8]| reader.read_lba(lba, buf).map_err(device_error);
    let slot = read_slot(&gpt, &mut read)?;
    let data_bytes = partition(&gpt, "userdata")?.sectors * LBA_SIZE as u64;
    let system = partition(&gpt, slot.system_partition())?;
    // Do not download a whole partition of filler or guess a version from its size.
    let mut header = [0; LBA_SIZE];
    read(system.first_lba as u32, &mut header)?;
    let firmware = if header.iter().all(|&b| b == 0xcc) {
        None
    } else {
        ensure!(
            header.starts_with(b"hsqs"),
            "Неизвестный формат {}",
            system.name
        );
        let image = read_partition(&gpt, &system.name, MAX_SYSTEM_SIZE, read, progress)?;
        let info = FirmwareInfo::from_device(slot, &image, read_devinfo)?;
        info.package(MODEL)?;
        Some(info)
    };
    log::info!(
        "Пакет для выбранной модели: {} {}",
        Package::PRESTIGIO.platform(),
        Package::PRESTIGIO.version()
    );
    Ok(LoaderInfo {
        partitions: gpt.entries.len(),
        data_bytes,
        active_slot: slot,
        firmware,
    })
}
