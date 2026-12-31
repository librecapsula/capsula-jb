//! Preserve the speaker's wpa_supplicant settings when provisioning a network.
use super::OverlayFile;
use ring::pbkdf2;
use serde::{Deserialize, Deserializer, Serialize};
use std::{fmt, num::NonZeroU32};

pub const WIFI_CONFIG: &str = "/overlay/upper/etc/wpa_supplicant.conf";
pub const MAX_WIFI_CONFIG: u64 = 1024 * 1024;
const STOCK_CONFIG: &[u8] = b"ctrl_interface=/var/run/wpa_supplicant\nupdate_config=1\nap_scan=1\n";

#[derive(Debug, thiserror::Error)]
pub enum WifiConfigError {
    #[error("Не удалось прочитать текущие настройки Wi-Fi.")]
    Invalid,
    #[error("На колонке уже есть сеть с максимальным приоритетом Wi-Fi.")]
    PriorityLimit,
}

/// A WPA-Personal profile. Only the key specific to this SSID is kept
/// after the settings dialog closes.
#[derive(Clone, Serialize, Deserialize)]
pub struct WifiNetwork {
    #[serde(deserialize_with = "deserialize_ssid")]
    ssid: String,
    #[serde(with = "hex")]
    psk: [u8; 32],
}

impl fmt::Debug for WifiNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiNetwork").finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error, Clone, Copy)]
pub enum WifiError {
    #[error("Введите имя сети длиной от 1 до 32 байт без управляющих символов.")]
    Ssid,
    #[error("Введите пароль длиной от 8 до 63 символов без управляющих знаков.")]
    Password,
}

fn validate_ssid(ssid: &str) -> Result<(), WifiError> {
    if !(1..=32).contains(&ssid.len()) || ssid.chars().any(char::is_control) {
        return Err(WifiError::Ssid);
    }
    Ok(())
}

fn deserialize_ssid<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let ssid = String::deserialize(de)?;
    validate_ssid(&ssid).map_err(serde::de::Error::custom)?;
    Ok(ssid)
}

impl WifiNetwork {
    pub fn new(ssid: &str, password: &str) -> Result<Self, WifiError> {
        validate_ssid(ssid)?;
        if !(8..=63).contains(&password.len()) || password.chars().any(char::is_control) {
            return Err(WifiError::Password);
        }
        let mut psk = [0; 32];
        // WPA-PSK uses the SSID bytes verbatim, including leading/trailing spaces.
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA1,
            NonZeroU32::new(4096).unwrap(),
            ssid.as_bytes(),
            password.as_bytes(),
            &mut psk,
        );
        Ok(Self {
            ssid: ssid.into(),
            psk,
        })
    }

    pub fn ssid(&self) -> &str {
        &self.ssid
    }

    /// Only touch the requested personal profile. Preserve all unrelated
    /// settings verbatim, including comments and non-UTF-8 SSIDs.
    pub fn file(&self, saved: &[u8]) -> Result<OverlayFile, WifiConfigError> {
        if saved.len() as u64 > MAX_WIFI_CONFIG || saved.contains(&0) {
            return Err(WifiConfigError::Invalid);
        }
        let saved = if saved.trim_ascii().is_empty() {
            STOCK_CONFIG
        } else {
            saved
        };
        let (target, priority) = self.profile(saved)?;
        let mut data = Vec::with_capacity(saved.len() + 256);
        let mut tail = &[][..];
        if let Some(range) = target {
            data.extend_from_slice(&saved[..range.start]);
            // Keep fields such as scan_ssid, bssid and the security policy.
            for line in saved[range.clone()].split_inclusive(|&b| b == b'\n') {
                if !matches!(setting(line), Some((b"psk" | b"priority" | b"disabled", _))) {
                    data.extend_from_slice(line);
                }
            }
            tail = &saved[range.end..];
        } else {
            data.extend_from_slice(saved);
            if !saved.ends_with(b"\n") {
                data.push(b'\n');
            }
            data.extend_from_slice(
                format!(
                    "\nnetwork={{\n\tssid={}\n\tkey_mgmt=WPA-PSK\n",
                    hex::encode(&self.ssid)
                )
                .as_bytes(),
            );
        }
        data.extend_from_slice(
            format!("\tpsk={}\n\tpriority={priority}\n", hex::encode(self.psk)).as_bytes(),
        );
        if tail.is_empty() {
            data.extend_from_slice(b"}\n");
        } else {
            data.extend_from_slice(tail);
        }
        Ok(OverlayFile {
            path: WIFI_CONFIG.into(),
            data,
            mode: 0o600,
        })
    }

    /// The range covers the body only. Excluding the selected profile from
    /// the maximum makes reapplying the same settings idempotent.
    fn profile(
        &self,
        saved: &[u8],
    ) -> Result<(Option<std::ops::Range<usize>>, i32), WifiConfigError> {
        let mut start = None;
        let mut target = None;
        let mut selected = 0;
        let mut highest = 0i32;
        let mut priority = 0;
        let mut matches_ssid = false;
        let mut personal = true;
        let mut pos = 0;
        for line in saved.split_inclusive(|&b| b == b'\n') {
            let offset = pos;
            pos += line.len();
            if let Some(body) = start
                && uncomment(line) == b"}"
            {
                if matches_ssid && personal && target.is_none() {
                    target = Some(body..offset);
                    selected = priority;
                } else {
                    highest = highest.max(priority);
                }
                start = None;
                continue;
            }
            let Some((key, value)) = setting(line) else {
                continue;
            };
            if key == b"network" {
                if start.is_some() || value != b"{" {
                    return Err(WifiConfigError::Invalid);
                }
                start = Some(pos);
                priority = 0;
                matches_ssid = false;
                personal = true;
            } else if start.is_some() {
                match key {
                    b"priority" => {
                        priority = std::str::from_utf8(value)
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .ok_or(WifiConfigError::Invalid)?
                    }
                    b"ssid" => {
                        matches_ssid = if let Some(quoted) = value.strip_prefix(b"\"") {
                            quoted.strip_suffix(b"\"") == Some(self.ssid.as_bytes())
                        } else {
                            hex::decode(value).is_ok_and(|s| s == self.ssid.as_bytes())
                        };
                    }
                    b"key_mgmt" => {
                        personal = value
                            .split(u8::is_ascii_whitespace)
                            .any(|s| s == b"WPA-PSK")
                    }
                    _ => {}
                }
            }
        }
        if start.is_some() {
            return Err(WifiConfigError::Invalid);
        }
        let next = highest
            .checked_add(1)
            .ok_or(WifiConfigError::PriorityLimit)?;
        Ok((target, selected.max(next)))
    }
}

fn uncomment(bytes: &[u8]) -> &[u8] {
    bytes.split(|&b| b == b'#').next().unwrap().trim_ascii()
}

fn setting(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut parts = line.splitn(2, |&b| b == b'=');
    let key = parts.next()?.trim_ascii();
    let value = parts.next()?.trim_ascii();
    // A quoted SSID can itself contain '#'.
    let value = if key == b"ssid" && value.starts_with(b"\"") {
        &value[..=value.iter().rposition(|&b| b == b'"')?]
    } else {
        uncomment(value)
    };
    Some((key, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_network_outranks_all_saved_profiles_without_rewriting_them() {
        let network = WifiNetwork::new("new", "password").unwrap();
        let original = b"country=DE\r\n# priority=999\r\n\
            network={\r\n\tssid=\"old#1\"\r\n\tpriority=17 # home\r\n}\r\n\
            network={\nssid=\"\xff\"\npriority=3\n}\n\
            network={\nssid=\"new\"\nkey_mgmt=NONE\n}";
        let file = network.file(original).unwrap();
        let appended = file.data.strip_prefix(original.as_slice()).unwrap();
        let text = std::str::from_utf8(appended).unwrap();
        assert!(text.starts_with("\n\nnetwork={\n\tssid=6e6577\n"));
        assert!(text.ends_with("\tpriority=18\n}\n"));
        assert_eq!(network.file(&file.data).unwrap().data, file.data);
    }

    #[test]
    fn a_matching_personal_profile_gets_the_new_key_and_keeps_other_options() {
        let network = WifiNetwork::new("a#b", "password").unwrap();
        for ssid in ["\"a#b\"", "612362"] {
            let saved = format!(
                "network={{\nssid={ssid}\nscan_ssid=1\npsk=\"old password\"\npriority=2\ndisabled=1\n}}\n\
                 network={{\nssid=\"another\"\npriority=7\n}}\n"
            );
            let out = network.file(saved.as_bytes()).unwrap();
            let text = std::str::from_utf8(&out.data).unwrap();
            assert_eq!(text.matches("network={").count(), 2);
            assert!(text.contains("scan_ssid=1\n\tpsk="));
            assert!(!text.contains("old password") && !text.contains("disabled=1"));
            assert!(text.contains("priority=8\n}\nnetwork={\nssid=\"another\"\npriority=7\n}"));
        }
    }

    #[test]
    fn unusable_current_config_never_falls_back_to_a_single_network() {
        let network = WifiNetwork::new("new", "password").unwrap();
        for config in [
            "network={\nssid=\"unterminated\"\n",
            "network={\npriority=bad\n}\n",
            "network={\npriority=2147483647\n}\n",
            "network={\nssid=\"broken\0\"\n}",
        ] {
            assert!(network.file(config.as_bytes()).is_err());
        }
    }
}
