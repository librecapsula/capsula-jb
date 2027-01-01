//! Tool configuration (resources/config.toml, embedded into the binary).
//!
//! The embedded loader settings apply to Capsula only. Prestigio uses
//! the stock Loader already running on the speaker.

use crate::model::Model;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// usbplug RAM-patch constants, bound to the embedded loader build.
    pub usbplug: UsbplugPatch,
    /// One target release per speaker model. Package hashes are board-specific.
    pub(crate) firmware_version: HashMap<Model, String>,
    /// Loader-mode instructions, shown while the tool waits for the device.
    pub hint: Hint,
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
        for (key, values) in [
            ("firmware_version", &self.firmware_version),
            ("hint.connect_text", &self.hint.connect_text),
        ] {
            for &model in Model::ALL {
                ensure!(
                    values.get(&model).is_some_and(|v| !v.trim().is_empty()),
                    "не заполнено {key}.{}",
                    model.name()
                );
            }
        }
        Ok(())
    }

    pub fn connect_text(&self, model: Model) -> &str {
        &self.hint.connect_text[&model]
    }
}

#[test]
fn missing_and_blank_firmware_versions_name_the_model() {
    let mut config = Config::embedded().clone();
    let model = Model::PrestigioSmartvoice;
    config.firmware_version.remove(&model);
    for value in [None, Some(""), Some("  ")] {
        if let Some(value) = value {
            config.firmware_version.insert(model, value.into());
        }
        assert_eq!(
            config.validate().unwrap_err().to_string(),
            "не заполнено firmware_version.prestigio-smartvoice"
        );
    }
}
