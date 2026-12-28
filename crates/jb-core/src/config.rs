//! Tool configuration (resources/config.toml, embedded into the binary).
//!
//! One configuration for all supported boards: the bring-up loader comes
//! from the Capsule-14 OTA and fits every board, and the RAM-patch
//! constants belong to that loader build.

use crate::model::Model;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// usbplug RAM-patch constants, bound to the embedded loader build.
    pub usbplug: UsbplugPatch,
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
    /// Loader-mode instructions keyed by the canonical model name
    /// (`Model::name`); `Config::embedded` refuses to start without an
    /// entry for every model in the registry.
    pub connect_text: HashMap<String, String>,
}

const EMBEDDED: &str = include_str!("../../../resources/config.toml");

impl Config {
    /// Parsed once per process (the CLI asks several times per run).
    /// A hint entry missing for a registry model is a broken embedded
    /// config — refuse at startup, naming the model.
    pub fn embedded() -> &'static Config {
        static PARSED: std::sync::LazyLock<Config> = std::sync::LazyLock::new(|| {
            let config: Config =
                toml::from_str(EMBEDDED).expect("resources/config.toml must parse");
            for &model in Model::ALL {
                assert!(
                    !config.connect_text(model).trim().is_empty(),
                    "resources/config.toml: пустой hint.connect_text для {}",
                    model.name()
                );
            }
            config
        });
        &PARSED
    }

    /// The loader-mode instructions of the model — the text both UIs
    /// show while waiting for the device.
    pub fn connect_text(&self, model: Model) -> &str {
        self.hint
            .connect_text
            .get(model.name())
            .unwrap_or_else(|| panic!("hint.connect_text.{} отсутствует", model.name()))
    }
}
