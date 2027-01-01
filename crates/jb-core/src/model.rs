//! The speaker model registry — the single definition both platform
//! crates (rockchip/amlogic) and both UIs (CLI/GUI) share. Adding a
//! model = a new variant in [`Model`] + an arm in `ALL`; everything
//! derived from the registry (the GUI menu, the backup layout scan,
//! the CLI `--model` vocabulary, the config hints) follows by itself.

use crate::config::{Config, Firmware};
use serde::{Deserialize, Serialize};

/// The supported speaker models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Model {
    /// The big Capsula (RK3308, rockchip).
    Capsula,
    /// The late-revision Capsula Mini (A113X, amlogic).
    CapsulaMiniAmlogic,
    /// Prestigio SmartVoice (RK3308, Rockchip).
    PrestigioSmartvoice,
}

/// Hardware family selected before USB discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformKind {
    Rockchip,
    Amlogic,
}

/// What the existing restore-stock command can do on this speaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockRestore {
    FirmwareOnly,
    RecoverLayout,
}

impl Model {
    /// The registry and its order: menu rows top to bottom, backup
    /// catalog scans, error vocabularies.
    pub const ALL: &'static [Model] = &[
        Model::Capsula,
        Model::CapsulaMiniAmlogic,
        Model::PrestigioSmartvoice,
    ];

    pub fn platform(self) -> PlatformKind {
        match self {
            Self::Capsula | Self::PrestigioSmartvoice => PlatformKind::Rockchip,
            Self::CapsulaMiniAmlogic => PlatformKind::Amlogic,
        }
    }

    /// Known before connection. A Capsula can also fall back to the stock
    /// loader at runtime, without gaining a stock-only restore action.
    pub fn requires_stock_loader(self) -> bool {
        matches!(self, Self::PrestigioSmartvoice)
    }

    pub fn stock_restore(self) -> Option<StockRestore> {
        match self.platform() {
            PlatformKind::Rockchip if self.requires_stock_loader() => {
                Some(StockRestore::FirmwareOnly)
            }
            PlatformKind::Rockchip => None,
            PlatformKind::Amlogic => Some(StockRestore::RecoverLayout),
        }
    }

    pub(crate) fn firmware(self) -> &'static Firmware {
        &Config::embedded().firmware[self.name()]
    }

    pub fn firmware_version(self) -> &'static str {
        &self.firmware().version
    }

    /// Target board when the installed system cannot be read.
    pub fn limited_platform(self) -> Option<&'static str> {
        self.firmware().limited_platform.as_deref()
    }

    /// The human label (the GUI menu, logs).
    pub fn label(&self) -> &'static str {
        match self {
            Model::Capsula => "Капсула (Большая)",
            Model::CapsulaMiniAmlogic => "Капсула Мини",
            Model::PrestigioSmartvoice => "Prestigio SmartVoice",
        }
    }

    /// The canonical name — one string, three roles by design: the
    /// CLI `--model` value, the backup layout segment
    /// (`backup/<name>/<serial>/` — serial numbers of different platforms
    /// may collide, so the layout is per-model) and the serde name in
    /// `backup.json` (kept in sync by the test below).
    pub fn name(&self) -> &'static str {
        match self {
            Model::Capsula => "capsula",
            Model::CapsulaMiniAmlogic => "capsula-mini-amlogic",
            Model::PrestigioSmartvoice => "prestigio-smartvoice",
        }
    }

    /// Parse the canonical model name — the same vocabulary as
    /// [`Model::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        Model::ALL.iter().copied().find(|m| m.name() == name)
    }

    /// The vocabulary for messages.
    pub fn names() -> String {
        Model::ALL
            .iter()
            .map(|m| m.name())
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

#[test]
fn cli_names_and_backup_manifests_use_the_same_model_ids() {
    for &model in Model::ALL {
        let json = serde_json::to_string(&model).unwrap();
        assert_eq!(json, format!("\"{}\"", model.name()));
        assert_eq!(Model::from_name(model.name()), Some(model));
    }
}
