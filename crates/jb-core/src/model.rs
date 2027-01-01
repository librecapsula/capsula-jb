//! The speaker model registry — the single definition both platform
//! crates (rockchip/amlogic) and both UIs (CLI/GUI) share. Adding a
//! model = a new variant in [`Model`] + an arm in `ALL`; everything
//! derived from the registry (the GUI menu, the backup layout scan,
//! the CLI `--model` vocabulary, the config hints) follows by itself.

use crate::config::Config;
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

impl Model {
    /// The registry and its order: menu rows top to bottom, backup
    /// catalog scans, error vocabularies.
    pub const ALL: &'static [Model] = &[
        Model::Capsula,
        Model::CapsulaMiniAmlogic,
        Model::PrestigioSmartvoice,
    ];

    /// Target release for the model, independent of the installed version.
    pub fn firmware_version(self) -> &'static str {
        &Config::embedded().firmware_version[&self]
    }

    /// A known stock firmware does not by itself enable backup or flashing.
    pub fn connection_only(self) -> bool {
        matches!(self, Self::PrestigioSmartvoice)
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
