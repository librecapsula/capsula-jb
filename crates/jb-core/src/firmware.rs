//! Buildroot firmware metadata from a live or backed-up system partition.
//! Never execute the captured binary or search the whole partition for
//! version strings: other programs and stale blocks have their own versions.

use crate::backup_catalog::BackupEntry;
use crate::model::Model;
use crate::ota::Package;
use anyhow::{Context, Result, ensure};
use std::fmt;

pub const DEVINFO: &str = "/usr/bin/devinfo";
pub const MAX_DEVINFO_SIZE: u64 = 1024 * 1024;
pub const MAX_SYSTEM_SIZE: u64 = 64 * 1024 * 1024;

/// Boot selection from the same source as the system image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootSlot {
    A,
    B,
}

impl BootSlot {
    pub fn boot_partition(self) -> &'static str {
        match self {
            Self::A => "boot_a",
            Self::B => "boot_b",
        }
    }

    pub fn vbmeta_partition(self) -> &'static str {
        match self {
            Self::A => "vbmeta_a",
            Self::B => "vbmeta_b",
        }
    }

    pub fn system_partition(self) -> &'static str {
        match self {
            Self::A => "system_a",
            Self::B => "system_b",
        }
    }
}

impl fmt::Display for BootSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::A => "A",
            Self::B => "B",
        })
    }
}

/// Only a flash is gated. A backup with an older build remains usable
/// for inspection and restore.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum FirmwareError {
    #[error("На колонке версия {found}. Для установки {target} нужен полный бэкап.")]
    Incompatible { found: String, target: &'static str },
    #[error("Для выбранной модели нет проверенного пакета {0}. Проверьте модель колонки.")]
    UnsupportedPlatform(String),
    #[error("Не удалось определить версию прошивки на колонке.")]
    Unknown,
}

/// Only a positive hardware and NAND check can turn an unrecognised
/// installation into an offer. I/O and identity failures are never offers.
#[derive(Debug, Clone, thiserror::Error)]
#[error("Не удалось определить разметку или прошивку колонки.")]
pub struct RecoveryAvailable {
    pub size: u64,
}

/// The boot selection and both system images come from disk, never from USB.
#[derive(Clone, Copy)]
pub struct Reader {
    pub active_slot: fn(&BackupEntry) -> Result<BootSlot>,
    pub read_devinfo: fn(&[u8]) -> Result<Vec<u8>>,
}

impl Reader {
    pub fn read_active(self, entry: &BackupEntry) -> Result<FirmwareInfo> {
        FirmwareInfo::from_backup(entry, (self.active_slot)(entry)?, self.read_devinfo)
    }

    /// A damaged or unrecognised filesystem must not hide the other slot
    /// or the boot selection recorded in the backup.
    pub fn inspect_slots(self, entry: &BackupEntry) -> BackupFirmware {
        let read = |slot| optional(|| SlotFirmware::read(entry, slot, self.read_devinfo));
        BackupFirmware {
            active_slot: optional(|| (self.active_slot)(entry)),
            slot_a: read(BootSlot::A),
            slot_b: read(BootSlot::B),
        }
    }
}

/// Optional metadata cannot invalidate a backup or interrupt a session,
/// even if a filesystem decoder panics on a malformed image.
pub fn inspect(entry: &BackupEntry, reader: Reader) -> Option<FirmwareInfo> {
    optional(|| reader.read_active(entry))
}

fn optional<T>(read: impl FnOnce() -> Result<T> + std::panic::UnwindSafe) -> Option<T> {
    let result = std::panic::catch_unwind(read)
        .unwrap_or_else(|_| Err(anyhow::anyhow!("ошибка разбора образа")));
    match result {
        Ok(info) => Some(info),
        Err(e) => {
            log::warn!("не удалось определить прошивку из бэкапа: {e:#}");
            None
        }
    }
}

#[derive(Clone, Debug)]
pub struct BackupFirmware {
    pub active_slot: Option<BootSlot>,
    slot_a: Option<SlotFirmware>,
    slot_b: Option<SlotFirmware>,
}

impl BackupFirmware {
    fn slot(&self, slot: BootSlot) -> Option<&SlotFirmware> {
        match slot {
            BootSlot::A => self.slot_a.as_ref(),
            BootSlot::B => self.slot_b.as_ref(),
        }
    }

    pub fn version(&self, slot: BootSlot) -> Option<&str> {
        Some(&self.slot(slot)?.fw_version)
    }

    pub fn active(&self) -> Option<FirmwareInfo> {
        let slot = self.active_slot?;
        Some(self.slot(slot)?.clone().into_active(slot))
    }
}

#[derive(Clone, Debug)]
struct SlotFirmware {
    platform: String,
    fw_version: String,
}

impl SlotFirmware {
    fn read(
        entry: &BackupEntry,
        slot: BootSlot,
        read_devinfo: fn(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        let partition = slot.system_partition();
        entry
            .read_image(partition, MAX_SYSTEM_SIZE)
            .and_then(|image| read_devinfo(&image))
            .and_then(|data| Self::from_devinfo(&data))
            .context(partition)
    }

    fn from_devinfo(data: &[u8]) -> Result<Self> {
        let (platform, fw_version) = FirmwareInfo::devinfo_fields(data)?;
        Ok(Self {
            platform: platform.into(),
            fw_version: fw_version.into(),
        })
    }

    fn into_active(self, active_slot: BootSlot) -> FirmwareInfo {
        FirmwareInfo {
            active_slot,
            platform: self.platform,
            fw_version: self.fw_version,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareInfo {
    pub active_slot: BootSlot,
    pub platform: String,
    pub fw_version: String,
}

impl fmt::Display for FirmwareInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ACTIVE_SLOT={} ({}) PLATFORM={} FW_VERSION={}",
            self.active_slot,
            self.active_slot.system_partition(),
            self.platform,
            self.fw_version
        )
    }
}

impl FirmwareInfo {
    /// The same selection drives the read and the displayed source. Never
    /// substitute the other slot if this image or its devinfo is missing.
    pub fn from_backup(
        entry: &BackupEntry,
        active_slot: BootSlot,
        read_devinfo: fn(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        SlotFirmware::read(entry, active_slot, read_devinfo)
            .map(|info| info.into_active(active_slot))
            .with_context(|| format!("ACTIVE_SLOT={active_slot}"))
    }

    /// Decode only bytes read from the active partition on this device.
    /// Malformed filesystem data must not take the session worker down.
    pub fn from_device(
        active_slot: BootSlot,
        image: &[u8],
        read_devinfo: fn(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        std::panic::catch_unwind(|| read_devinfo(image))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("ошибка разбора образа")))
            .and_then(|data| Self::from_devinfo(active_slot, &data))
            .context(active_slot.system_partition())
            .context(FirmwareError::Unknown)
    }

    pub fn package(&self, model: Model) -> Result<Package, FirmwareError> {
        Package::new(model, &self.platform)
            .map_err(|_| FirmwareError::UnsupportedPlatform(self.platform.clone()))
    }

    pub fn check_version(&self, model: Model) -> Result<(), FirmwareError> {
        let target = self.package(model)?.version();
        if self.fw_version == target {
            Ok(())
        } else {
            Err(FirmwareError::Incompatible {
                found: self.fw_version.clone(),
                target,
            })
        }
    }

    pub(crate) fn from_devinfo(active_slot: BootSlot, data: &[u8]) -> Result<Self> {
        Ok(SlotFirmware::from_devinfo(data)?.into_active(active_slot))
    }

    /// In the stock devinfo ELF, each string literal immediately precedes
    /// its printf format (with optional NUL padding). The order of the
    /// fields changed between releases. Match exact formats independently.
    pub(crate) fn devinfo_fields(data: &[u8]) -> Result<(&str, &str)> {
        ensure!(
            data.starts_with(b"\x7fELF") && data.len() as u64 <= MAX_DEVINFO_SIZE,
            "неизвестный формат {DEVINFO}"
        );
        let platform = literal(data, b"PLATFORM=%s\n").context("PLATFORM")?;
        let fw = literal(data, b"FW_VERSION=%s\n").context("FW_VERSION")?;

        ensure!(
            valid_token(platform) && platform.starts_with(|c: char| c.is_ascii_alphanumeric()),
            "некорректная платформа"
        );
        let (major, rest) = fw.split_once('.').context("нет номера версии")?;
        ensure!(
            valid_token(fw) && digits(major) && rest.starts_with(|c: char| c.is_ascii_digit()),
            "некорректная версия прошивки"
        );
        Ok((platform, fw))
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn valid_token(s: &str) -> bool {
    s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
}

fn literal<'a>(data: &'a [u8], format: &[u8]) -> Option<&'a str> {
    let mut previous = None;
    let mut value = None;
    // split_inclusive excludes an unterminated marker at the end of a
    // truncated binary. Only convert the requested literal to UTF-8.
    for field in data.split_inclusive(|&b| b == 0) {
        let Some(s) = field.strip_suffix(&[0]) else {
            break;
        };
        if s.is_empty() {
            continue;
        }
        if s == format {
            if value.is_some() {
                return None;
            }
            value = Some(std::str::from_utf8(previous?).ok()?);
        }
        previous = Some(s);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_and_firmware_are_sufficient() {
        for platform in ["Capsula-mini-6", "Capsule-15", "Capsule"] {
            let data = format!(
                "\x7fELF\0{platform}\0\0PLATFORM=%s\n\0\0\x0044.90\0FW_VERSION=%s\n\0SW_VERSION=%s\n\0"
            );
            let info = FirmwareInfo::from_devinfo(BootSlot::A, data.as_bytes()).unwrap();
            assert_eq!(info.active_slot, BootSlot::A);
            assert_eq!(info.platform, platform);
            assert_eq!(info.fw_version, "44.90");
        }
    }

    #[test]
    fn older_layout_does_not_confuse_sw_with_fw() {
        let data = b"\x7fELF\x0035.6\0SW_VERSION=%s\n\x0032.7.2-prod\0FW_VERSION=%s\n\0Capsula-mini-6\0PLATFORM=%s\n\0";
        let info = FirmwareInfo::from_devinfo(BootSlot::B, data).unwrap();
        assert_eq!(
            info.to_string(),
            "ACTIVE_SLOT=B (system_b) PLATFORM=Capsula-mini-6 FW_VERSION=32.7.2-prod"
        );
    }

    #[test]
    fn rejects_missing_duplicate_or_malformed_literals() {
        let prefix = b"\x7fELF\0Capsule-15\0PLATFORM=%s\n\0";
        for tail in [
            &b"44.90\0SW_VERSION=%s\n\0"[..],
            b"44.90\0FW_VERSION=%s\n\0FW_VERSION=%s\n\0",
            b"Capsule-14\0PLATFORM=%s\n\x0044.90\0FW_VERSION=%s\n\0",
            b"bad\nvalue\0FW_VERSION=%s\n\0",
        ] {
            assert!(
                FirmwareInfo::from_devinfo(BootSlot::A, &[&prefix[..], tail].concat()).is_err()
            );
        }
    }
}
