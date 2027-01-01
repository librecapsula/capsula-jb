//! Tool configuration (resources/config.toml, embedded into the binary).
//!
//! The embedded loader settings apply to Capsula only. Prestigio uses
//! the stock Loader already running on the speaker.

use crate::model::{Model, PlatformKind};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::HashMap;
use std::num::NonZeroUsize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// usbplug RAM-patch constants, bound to the embedded loader build.
    pub usbplug: UsbplugPatch,
    pub(crate) ota_host: String,
    /// The catalog includes firmware for speakers outside the device picker.
    pub(crate) firmware: HashMap<String, Firmware>,
    /// Loader-mode instructions, shown while the tool waits for the device.
    pub hint: Hint,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Firmware {
    pub version: String,
    pub limited_platform: Option<String>,
    pub packages: HashMap<String, PackageMetadata>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageMetadata {
    pub size: NonZeroUsize,
    #[serde(with = "hex")]
    pub sha256: [u8; 32],
}

#[derive(Debug, Clone, Deserialize)]
pub struct UsbplugPatch {
    /// Address of the u32 LE read limit (in sectors) inside the running
    /// usbplug; the stock value is 0x10000, everything above reads as 0xCC.
    pub read_limit_addr: u32,
    pub signature1_addr: u32,
    pub signature1_hex: String,
    pub signature2_addr: u32,
    pub signature2_hex: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Hint {
    /// Loader-mode instructions keyed by the same model names as firmware versions.
    pub connect_text: HashMap<Model, String>,
}

const EMBEDDED: &str = include_str!("../../../resources/config.toml");

impl Config {
    /// Parsed once per process (the CLI asks several times per run).
    /// Reject incomplete model entries before attempting a connection.
    pub fn embedded() -> &'static Config {
        static PARSED: std::sync::LazyLock<Config> = std::sync::LazyLock::new(|| {
            let config: Config =
                toml::from_str(EMBEDDED).expect("resources/config.toml must parse");
            config.validate().expect("resources/config.toml");
            config
        });
        &PARSED
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.ota_host.split('.').all(|label| !label.is_empty()
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')),
            "ожидалось имя сервера в ota_host"
        );
        for (name, firmware) in &self.firmware {
            ensure!(
                !firmware.version.trim().is_empty(),
                "не заполнено firmware.{name}.version"
            );
            ensure!(
                !firmware.packages.is_empty(),
                "не заполнено firmware.{name}.packages"
            );
            if let Some(board) = &firmware.limited_platform {
                ensure!(
                    firmware.packages.contains_key(board),
                    "нет пакета для firmware.{name}.limited_platform"
                );
            }
        }
        for &model in Model::ALL {
            let name = model.name();
            ensure!(
                self.hint
                    .connect_text
                    .get(&model)
                    .is_some_and(|v| !v.trim().is_empty()),
                "не заполнено hint.connect_text.{name}"
            );
            let firmware = self
                .firmware
                .get(name)
                .with_context(|| format!("не заполнено firmware.{name}"))?;
            let needs_limited_platform = model.platform() == PlatformKind::Rockchip;
            ensure!(
                firmware.limited_platform.is_some() == needs_limited_platform,
                "проверьте firmware.{name}.limited_platform"
            );
        }
        Ok(())
    }

    pub fn connect_text(&self, model: Model) -> &str {
        &self.hint.connect_text[&model]
    }
}

#[test]
fn each_speaker_requires_a_firmware_entry_and_version() {
    let name = Model::PrestigioSmartvoice.name();
    let mut config = Config::embedded().clone();
    config.firmware.get_mut(name).unwrap().version = "  ".into();
    assert!(config.validate().unwrap_err().to_string().contains(name));
    config.firmware.remove(name);
    assert!(config.validate().unwrap_err().to_string().contains(name));
}

#[test]
fn limited_compatibility_requires_a_package_for_the_selected_model() {
    for (model, board) in [
        (Model::PrestigioSmartvoice, Some("Capsule-14")),
        (Model::Capsula, None),
        (Model::CapsulaMiniAmlogic, Some("Capsula-mini-6")),
    ] {
        let mut config = Config::embedded().clone();
        config
            .firmware
            .get_mut(model.name())
            .unwrap()
            .limited_platform = board.map(String::from);
        assert!(config.validate().is_err());
    }
}

#[test]
fn package_metadata_requires_positive_size_and_a_sha256_digest() {
    for (size, hash) in [
        (0, "ab".repeat(32)),
        (1, "ab".repeat(31)),
        (1, "xx".repeat(32)),
    ] {
        let input = format!("size = {size}\nsha256 = \"{hash}\"");
        assert!(toml::from_str::<PackageMetadata>(&input).is_err());
    }
}

#[test]
fn catalog_only_packages_are_isolated_from_connected_models() {
    let config = Config::embedded();
    assert_eq!(config.firmware["orca"].version, "44.87");
    let orca = &config.firmware["orca"].packages["orca-1"];
    assert_eq!(orca.size.get(), 114_960_896);
    for &model in Model::ALL {
        assert!(crate::ota::Package::new(model, "orca-1").is_err());
    }
}
