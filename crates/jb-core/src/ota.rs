//! Stock OTA for the platform identified on the speaker.
//! Pin the complete packages, including the partition table/manifest and
//! signatures, before either backend gets to parse any network input.

use crate::config::Config;
use crate::firmware::{BootSlot, FirmwareError, FirmwareInfo};
use crate::format::humansize;
use crate::model::{Model, PlatformKind};
use crate::progress::{Progress, ProgressFn};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Update {
    source: Source,
    model: Model,
    package: Package,
}

#[derive(Clone, Debug)]
enum Source {
    Installed(FirmwareInfo),
    Limited(BootPriorities),
}

/// Both slots get the same firmware. Only the final misc write depends on A/B.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootPriorities {
    Preserve,
    RestorePriorities,
}

impl Update {
    pub fn new(model: Model, source: FirmwareInfo) -> Result<Self> {
        ensure!(
            !model.requires_stock_loader(),
            "для {} доступна только установка штатной прошивки в оба слота",
            model.label()
        );
        let package = Package::new(model, &source.platform)?;
        Ok(Self {
            source: Source::Installed(source),
            model,
            package,
        })
    }

    /// The stock loader cannot identify the installed platform or version.
    pub fn limited(model: Model, boot: BootPriorities) -> Result<Self> {
        let platform = model
            .limited_platform()
            .context("для этой модели нет пакета ограниченной совместимости")?;
        Ok(Self {
            source: Source::Limited(boot),
            model,
            package: Package::new(model, platform)?,
        })
    }

    pub fn model(&self) -> Model {
        self.model
    }

    pub(crate) fn download_size(&self) -> u64 {
        self.package.size as u64
    }

    pub fn download(&self, progress: ProgressFn) -> Result<Vec<u8>> {
        self.package.download(progress)
    }

    pub fn verify_devinfo(&self, data: &[u8]) -> Result<()> {
        self.package.verify_devinfo(data)
    }

    /// Only single-slot updates require a live selection.
    pub fn active_slot(&self) -> Option<BootSlot> {
        match &self.source {
            Source::Installed(info) => Some(info.active_slot),
            Source::Limited(_) => None,
        }
    }

    pub fn target_slots(&self) -> &'static [BootSlot] {
        use BootSlot::{A, B};
        match self.active_slot() {
            None => &[B, A],
            Some(A) => &[A],
            Some(B) => &[B],
        }
    }

    pub fn repairs_misc(&self) -> bool {
        matches!(
            self.source,
            Source::Limited(BootPriorities::RestorePriorities)
        )
    }

    pub fn source_version(&self) -> Option<&str> {
        match &self.source {
            Source::Installed(info) => Some(&info.fw_version),
            Source::Limited(_) => None,
        }
    }

    pub fn is_limited(&self) -> bool {
        matches!(self.source, Source::Limited(_))
    }

    pub fn platform(&self) -> &str {
        self.package.platform
    }

    pub fn target_version(&self) -> &'static str {
        self.package.version
    }

    pub(crate) fn installed(self) -> Option<FirmwareInfo> {
        match self.source {
            Source::Installed(info) => Some(FirmwareInfo {
                fw_version: self.package.version.into(),
                ..info
            }),
            // Restricted writes lack full read-back, even after a successful reboot.
            Source::Limited(_) => None,
        }
    }

    pub(crate) fn partitions(&self) -> Vec<&'static str> {
        let mut parts = Vec::new();
        for slot in self.target_slots() {
            parts.extend([slot.system_partition(), slot.boot_partition()]);
            if self.model.platform() == PlatformKind::Rockchip {
                parts.push(slot.vbmeta_partition());
            }
        }
        parts
    }

    pub fn description(&self) -> String {
        let parts = self.partitions().join(", ");
        let device = match self.model.platform() {
            PlatformKind::Rockchip => self.platform(),
            PlatformKind::Amlogic => self.model.label(),
        };
        let (version, target) = match &self.source {
            Source::Installed(info) => (
                format!("версия {}", info.fw_version),
                format!("активный слот {}", info.active_slot),
            ),
            Source::Limited(_) => ("текущая версия неизвестна".into(), "оба слота".into()),
        };
        format!(
            "{device} · {version}. Скачаю прошивку {} с {} ({}) и обновлю {target} ({parts}).",
            self.target_version(),
            Config::embedded().ota_host,
            humansize(self.package.size as u64),
        )
    }
}

/// A pinned release, independent of the installed version and slot.
/// Recovery has no usable source system from which to construct an Update.
#[derive(Clone, Debug)]
pub struct Package {
    platform: &'static str,
    pub(crate) version: &'static str,
    size: usize,
    sha256: [u8; 32],
}

impl Package {
    pub fn new(model: Model, platform: &str) -> Result<Self, FirmwareError> {
        let firmware = model.firmware();
        let (platform, metadata) = firmware
            .packages
            .get_key_value(platform)
            .ok_or_else(|| FirmwareError::UnsupportedPlatform(platform.into()))?;
        Ok(Self {
            platform,
            version: &firmware.version,
            size: metadata.size.get(),
            sha256: metadata.sha256,
        })
    }

    fn url(&self) -> String {
        format!(
            "https://{}/{}/{}?capsula_jb={}",
            Config::embedded().ota_host,
            self.platform,
            self.version,
            env!("CARGO_PKG_VERSION")
        )
    }

    pub fn download(&self, progress: ProgressFn) -> Result<Vec<u8>> {
        let url = self.url();
        progress(Progress::Step(format!(
            "Скачиваю прошивку {}",
            self.platform
        )));
        let agent = ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(300)))
            .build()
            .new_agent();
        let mut response = agent
            .get(&url)
            .call()
            .with_context(|| format!("загрузка {url}"))?;
        ensure!(
            response.status() == 200,
            "сервер обновлений вернул {}",
            response.status()
        );
        let body = response.body_mut();
        ensure!(
            body.content_length().is_none_or(|n| n == self.size as u64),
            "неожиданный размер обновления"
        );
        self.receive(body.as_reader(), progress)
    }

    /// Read and authenticate a complete package, including its manifest.
    pub fn receive(&self, mut reader: impl Read, progress: ProgressFn) -> Result<Vec<u8>> {
        let name = format!("Загрузка {}", self.version);
        let total = self.size as u64;
        progress(Progress::TransferStart {
            name: name.clone(),
            bytes: total,
        });
        let mut data = vec![0; self.size];
        let mut done = 0;
        for chunk in data.chunks_mut(256 * 1024) {
            reader
                .read_exact(chunk)
                .context("неполный файл обновления")?;
            done += chunk.len() as u64;
            progress(Progress::TransferProgress {
                name: name.clone(),
                done,
                total,
            });
        }
        ensure!(
            reader.read(&mut [0])? == 0,
            "файл обновления больше ожидаемого"
        );
        progress(Progress::TransferDone { name });
        progress(Progress::Step("Проверяю пакет обновления".into()));
        ensure!(
            Sha256::digest(&data).as_slice() == self.sha256,
            "не совпала SHA256 прошивки {}",
            self.platform
        );
        Ok(data)
    }

    pub fn verify_devinfo(&self, data: &[u8]) -> Result<()> {
        let (platform, version) = FirmwareInfo::devinfo_fields(data)?;
        ensure!(
            platform == self.platform && version == self.version,
            "в пакете {platform} {version}, ожидалась {} {}",
            self.platform,
            self.version
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(platform: &str) -> FirmwareInfo {
        FirmwareInfo {
            platform: platform.into(),
            fw_version: "41.4".into(),
            active_slot: BootSlot::B,
        }
    }

    #[test]
    fn exact_board_and_application_version() {
        let update = Update::new(Model::CapsulaMiniAmlogic, source("Capsula-mini-6")).unwrap();
        assert!(update.description().starts_with("Капсула Мини ·"));
        assert!(!update.description().contains("Capsula-mini-6"));
        assert_eq!(
            update.package.url(),
            concat!(
                "https://vcfw.vkcdn.ru/Capsula-mini-6/44.90?capsula_jb=",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert!(Update::new(Model::Capsula, source("Capsula-mini-6")).is_err());
        assert!(Update::new(Model::Capsula, source("Capsule-16")).is_err());
        for (board, version) in [("Capsule-14", "44.90"), ("Capsula-mini-6", "44.91")] {
            let other = format!("\x7fELF\0{board}\0PLATFORM=%s\n\0{version}\0FW_VERSION=%s\n\0");
            assert!(update.verify_devinfo(other.as_bytes()).is_err());
        }
    }

    #[test]
    fn platform_and_version_are_both_required_even_on_the_same_soc() {
        let model = Model::PrestigioSmartvoice;
        let package = Package::new(model, "prestigio-smartvoice-1").unwrap();
        assert_eq!(package.version, "29.13.4-prod");
        assert!(
            package
                .url()
                .contains("/prestigio-smartvoice-1/29.13.4-prod?")
        );
        assert!(Package::new(model, "Capsule-14").is_err());
        assert!(Package::new(model, "RK3308").is_err());
        assert!(Package::new(Model::Capsula, "prestigio-smartvoice-1").is_err());
        let mut installed = source("prestigio-smartvoice-1");
        installed.fw_version = "29.13.4-prod".into();
        installed.check_version(model).unwrap();
        assert!(installed.check_version(Model::Capsula).is_err());
        assert!(Update::new(model, installed).is_err());
        for (platform, version, ok) in [
            ("prestigio-smartvoice-1", "29.13.4-prod", true),
            ("prestigio-smartvoice-1", "29.13.4", false),
            ("prestigio-smartvoice-1", "44.90", false),
            ("Capsule-14", "29.13.4-prod", false),
        ] {
            let data = format!("\x7fELF\0{version}\0FW_VERSION=%s\n\0{platform}\0PLATFORM=%s\n\0");
            assert_eq!(package.verify_devinfo(data.as_bytes()).is_ok(), ok);
        }
    }

    #[test]
    fn truncated_oversized_and_corrupt_downloads_are_rejected() {
        let mut update = Package::new(Model::Capsula, "Capsule-14").unwrap();
        update.size = 3;
        update.sha256 = Sha256::digest(b"abc").into();
        for bad in ["ab", "abcd", "bad"] {
            assert!(update.receive(bad.as_bytes(), &|_| {}).is_err());
        }
        assert_eq!(update.receive(&b"abc"[..], &|_| {}).unwrap(), b"abc");
    }
}
