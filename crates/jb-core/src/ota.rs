//! Stock OTA for the platform identified on the speaker.
//! Pin the complete packages, including the partition table/manifest and
//! signatures, before either backend gets to parse any network input.

use crate::firmware::{BootSlot, FirmwareInfo, REQUIRED_VERSION};
use crate::format::humansize;
use crate::model::Model;
use crate::progress::{Progress, ProgressFn};
use anyhow::{Context, Result, bail, ensure};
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
    FirstGeneration(FirstgenBoot),
}

/// Both slots get the same firmware. Only the final misc write depends on A/B.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstgenBoot {
    Preserve,
    RestorePriorities,
}

impl Update {
    pub fn new(model: Model, source: FirmwareInfo) -> Result<Self> {
        let package = Package::new(model, &source.platform)?;
        Ok(Self {
            source: Source::Installed(source),
            model,
            package,
        })
    }

    /// All first-generation speakers use the Capsule-14 board.
    pub fn firstgen(boot: FirstgenBoot) -> Result<Self> {
        Ok(Self {
            source: Source::FirstGeneration(boot),
            model: Model::Capsula,
            package: Package::new(Model::Capsula, "Capsule-14")?,
        })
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
            Source::FirstGeneration(_) => None,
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
            Source::FirstGeneration(FirstgenBoot::RestorePriorities)
        )
    }

    pub fn source_version(&self) -> Option<&str> {
        match &self.source {
            Source::Installed(info) => Some(&info.fw_version),
            Source::FirstGeneration(_) => None,
        }
    }

    pub fn is_firstgen(&self) -> bool {
        matches!(self.source, Source::FirstGeneration(_))
    }

    pub fn platform(&self) -> &str {
        &self.package.platform
    }

    pub(crate) fn installed(self) -> Option<FirmwareInfo> {
        match self.source {
            Source::Installed(info) => Some(FirmwareInfo {
                fw_version: REQUIRED_VERSION.into(),
                ..info
            }),
            // Restricted writes lack full read-back, even after a successful reboot.
            Source::FirstGeneration(_) => None,
        }
    }

    pub(crate) fn partitions(&self) -> Vec<&'static str> {
        let mut parts = Vec::new();
        for slot in self.target_slots() {
            parts.extend([slot.system_partition(), slot.boot_partition()]);
            if self.model == Model::Capsula {
                parts.push(slot.vbmeta_partition());
            }
        }
        parts
    }

    pub fn description(&self) -> String {
        let parts = self.partitions().join(", ");
        let device = match self.model {
            Model::Capsula => self.platform(),
            Model::CapsulaMiniAmlogic => self.model.label(),
        };
        let (version, target) = match &self.source {
            Source::Installed(info) => (
                format!("версия {}", info.fw_version),
                format!("активный слот {}", info.active_slot),
            ),
            Source::FirstGeneration(_) => ("текущая версия неизвестна".into(), "оба слота".into()),
        };
        format!(
            "{device} · {version}. Скачаю прошивку {REQUIRED_VERSION} с vcfw.vkcdn.ru ({}) и обновлю {target} ({parts}).",
            humansize(self.package.size as u64),
        )
    }
}

/// A pinned release, independent of the installed version and slot.
/// Recovery has no usable source system from which to construct an Update.
#[derive(Clone, Debug)]
pub struct Package {
    platform: String,
    size: usize,
    sha256: &'static str,
}

impl Package {
    pub fn new(model: Model, platform: &str) -> Result<Self> {
        // Original 44.90 files from vcfw.vkcdn.ru. Never substitute another
        // board revision, even when the file size or loader is identical.
        let (size, sha256) = match (model, platform) {
            (Model::Capsula, "Capsule-14") => (
                49_494_545,
                "b13af88714cfc114f2c6909c6e56a2ecbefc77d4fb857df0e78bacff0a44ad26",
            ),
            (Model::Capsula, "Capsule-15") => (
                50_924_049,
                "aa219c810cfe5c0ac9d761832962ff33236e484a377b5076ee3cb1e56347fde4",
            ),
            (Model::Capsula, "Capsula-mini-2") => (
                50_952_721,
                "eedeffe4585a24a199a89f11f6d06e94c62a1ef9ee3e148c578c390fd36e9286",
            ),
            (Model::Capsula, "Capsula-mini-4") => (
                50_919_953,
                "ea941360e203353d39f417ba5be6562a1004422240ea2aabede28ee67082c152",
            ),
            (Model::Capsula, "Capsula-mini-5") => (
                50_924_049,
                "3f62aafa96ca3db2ef072afde919cc2d5d3663d493ec3fd55663db41420100f0",
            ),
            (Model::CapsulaMiniAmlogic, "Capsula-mini-6") => (
                63_473_152,
                "7aa9055240b33f4115524b7d7b149653ae867309870baa2ce6e64382d050641c",
            ),
            _ => bail!(
                "для {} ({}) нет проверенного обновления до {REQUIRED_VERSION}",
                platform,
                model.label()
            ),
        };
        Ok(Self {
            platform: platform.into(),
            size,
            sha256,
        })
    }

    fn url(&self) -> String {
        format!(
            "https://vcfw.vkcdn.ru/{}/{REQUIRED_VERSION}?capsula_jb={}",
            self.platform,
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
        let name = format!("Загрузка {REQUIRED_VERSION}");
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
            hex::encode(Sha256::digest(&data)) == self.sha256,
            "не совпала SHA256 прошивки {}",
            self.platform
        );
        Ok(data)
    }

    pub fn verify_devinfo(&self, data: &[u8]) -> Result<()> {
        let (platform, version) = FirmwareInfo::devinfo_fields(data)?;
        ensure!(
            platform == self.platform && version == REQUIRED_VERSION,
            "в пакете {platform} {version}, ожидалась {} {REQUIRED_VERSION}",
            self.platform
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
    fn truncated_oversized_and_corrupt_downloads_are_rejected() {
        let mut update = Package::new(Model::Capsula, "Capsule-14").unwrap();
        update.size = 3;
        update.sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        for bad in ["ab", "abcd", "bad"] {
            assert!(update.receive(bad.as_bytes(), &|_| {}).is_err());
        }
        assert_eq!(update.receive(&b"abc"[..], &|_| {}).unwrap(), b"abc");
    }
}
