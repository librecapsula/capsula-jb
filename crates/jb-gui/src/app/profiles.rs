//! Advanced GUI settings by speaker. Never persist one-off destructive flags.
use anyhow::{Context, Result, anyhow};
use jb_core::overlay::WifiNetwork;
use jb_core::scenario::Params;
use jb_core::session::Identity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

const FILE: &str = "settings.toml";

#[derive(Serialize, Deserialize)]
struct Profile {
    adbd: bool,
    disable_voice_agent: bool,
    wifi: Option<WifiNetwork>,
}

fn key(identity: &Identity) -> String {
    format!("{}:{}", identity.model.name(), identity.serial)
}

fn read(dir: &Path) -> Result<BTreeMap<String, Profile>> {
    let text = match fs::read_to_string(dir.join(FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e.into()),
    };
    // TOML diagnostics can include the source line with a usable network key.
    toml::from_str(&text).map_err(|_| anyhow!("неверный формат settings.toml"))
}

pub(super) fn load(dir: &Path, identity: &Identity) -> Result<Option<Params>> {
    Ok(read(dir)?.remove(&key(identity)).map(|profile| Params {
        adbd: profile.adbd,
        disable_voice_agent: profile.disable_voice_agent,
        wifi: profile.wifi,
        ..Params::default()
    }))
}

pub(super) fn save(dir: &Path, identity: &Identity, settings: &Params) -> Result<()> {
    let mut profiles = read(dir)?;
    profiles.insert(
        key(identity),
        Profile {
            adbd: settings.adbd,
            disable_voice_agent: settings.disable_voice_agent,
            wifi: settings.wifi.clone(),
        },
    );
    let text =
        toml::to_string(&profiles).map_err(|_| anyhow!("ошибка формирования settings.toml"))?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)?;
    // NamedTempFile creates a private file (0600 on Unix). Replace the old
    // config only after the entire new one has reached disk.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(dir.join(FILE))
        .context("замена settings.toml")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jb_core::model::Model;

    fn speaker(model: Model, serial: &str) -> Identity {
        Identity {
            model,
            serial: serial.into(),
            firstgen: false,
            restricted_loader: false,
        }
    }

    #[test]
    fn saved_key_is_private_and_scoped_to_the_exact_speaker() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("config");
        let path = dir.join(FILE);
        let a = speaker(Model::Capsula, "A");
        let b = speaker(Model::Capsula, "B");
        let settings = Params {
            wifi: Some(WifiNetwork::new("IEEE", "password").unwrap()),
            ..Params::default()
        };
        save(&dir, &a, &settings).unwrap();
        assert!(load(&dir, &b).unwrap().is_none());
        assert!(
            load(&dir, &speaker(Model::CapsulaMiniAmlogic, "A"))
                .unwrap()
                .is_none()
        );
        save(&dir, &b, &Params::default()).unwrap();

        let stored = fs::read_to_string(&path).unwrap();
        assert!(!stored.contains("password"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for entry in [&dir, &path] {
                assert_eq!(entry.metadata().unwrap().permissions().mode() & 0o077, 0);
            }
        }
        let wifi = load(&dir, &a).unwrap().unwrap().wifi.unwrap();
        let config = String::from_utf8(wifi.file(&[]).unwrap().data).unwrap();
        assert!(
            config.contains("psk=f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e")
        );
        save(&dir, &a, &Params::default()).unwrap();
        assert!(!fs::read_to_string(path).unwrap().contains("psk"));
    }

    #[test]
    fn invalid_config_is_neither_logged_nor_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let id = speaker(Model::Capsula, "A");
        for (ssid, psk) in [("", "ab".repeat(32)), ("test", "bad-key".into())] {
            let text = format!(
                r#"["capsula:A"]
adbd = false
disable_voice_agent = true
["capsula:A".wifi]
ssid = "{ssid}"
psk = "{psk}"
"#
            );
            fs::write(&path, &text).unwrap();
            let err = load(dir.path(), &id).unwrap_err();
            assert!(!format!("{err:?}").contains(&psk));
            assert!(save(dir.path(), &id, &Params::default()).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }
}
