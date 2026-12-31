//! Both front ends keep local output intact and mask only the exported copy.
use regex::{Captures, Regex};
use std::sync::LazyLock;

pub(super) fn serial_prefix(serial: &str) -> Option<&str> {
    (serial.len() > 6
        && serial
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then(|| &serial[..6])
}

fn masked_serial(serial: &str) -> String {
    match serial_prefix(serial) {
        Some(prefix) => format!("{prefix}…"),
        None => "[скрыто]".into(),
    }
}

/// Keep earlier identities across reconnects. A device can appear in the
/// log before the session reports its identity, or inside a diagnostic path.
#[derive(Default)]
pub(super) struct LogMask {
    replacements: Vec<(String, String)>,
}

impl LogMask {
    pub(super) fn remember_serial(&mut self, serial: &str) {
        if !serial.is_empty() {
            let public = masked_serial(serial);
            self.remember(serial, &public);
            self.remember(&crate::backup_store::dir_name(serial), &public);
        }
    }

    pub(super) fn hide(&mut self, value: &str) {
        self.remember(value, "[скрыто]");
    }

    fn remember(&mut self, value: &str, public: &str) {
        if !value.is_empty() && !self.replacements.iter().any(|(old, _)| old == value) {
            self.replacements
                .push((value.to_owned(), public.to_owned()));
            // Replace a complete path before its serial number component.
            self.replacements
                .sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        }
    }

    pub(super) fn apply(&self, log: &str) -> String {
        static SECRET: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"(?i)(\b(?:ssid|psk|password|capsula_wifi_password)\b(?:[ \t]*[:=][ \t]*|[ \t]+))",
                r#"(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,;]+)"#,
            ))
            .unwrap()
        });
        // A failed connection may have logged an identifier without ever
        // reaching DeviceConnected. Recognise explicit fields in those logs.
        static SERIAL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"(?i)(\b(?:serial(?:[ _-]?number)?|deviceid|s/n|серийный номер колонки)\b",
                r"(?:[ \t]*[:=][ \t]*|[ \t]+))",
                r#"("[^"\r\n]*"|'[^'\r\n]*'|[^\s,;)\]]+)"#,
            ))
            .unwrap()
        });
        static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b|\b(?:[a-f0-9]{2}:){5}[a-f0-9]{2}\b")
                .unwrap()
        });
        static HOME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?i)(?:[a-z]:[\\/]users[\\/]|/(?:home|users)/)(?:[^/\\\r\n]+[\\/]|[^/\\\s]+)",
            )
            .unwrap()
        });
        let log = SECRET.replace_all(log, "$1[скрыто]");
        let mut log = SERIAL
            .replace_all(&log, |fields: &Captures<'_>| {
                let value = &fields[2];
                let token = value.trim_end_matches(['.', ':']);
                let punctuation = &value[token.len()..];
                let serial = token.trim_matches(['"', '\'']);
                format!("{}{}{punctuation}", &fields[1], masked_serial(serial))
            })
            .into_owned();
        for (value, public) in &self.replacements {
            log = log.replace(value, public);
        }
        let log = ADDRESS.replace_all(&log, "[адрес]");
        HOME.replace_all(&log, "~/").into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_six_characters_before_connection_and_across_reconnects() {
        let mut mask = LogMask::default();
        mask.remember_serial("ABC123-PRIVATE");
        mask.remember_serial("SECOND-DEVICE");
        mask.hide("/mnt/private/SECOND-DEVICE");
        let log = mask.apply(concat!(
            "S/N PRE0014567, serial=SHORT; deviceid=\"123456\" S/N End001789.\n",
            "серийный номер колонки ABC123-PRIVATE\n",
            "USB ABC123-PRIVATE -> SECOND-DEVICE\n",
            "ERROR /mnt/private/SECOND-DEVICE/boot_a.img",
        ));
        assert_eq!(
            log,
            concat!(
                "S/N PRE001…, serial=[скрыто]; deviceid=[скрыто] S/N End001….\n",
                "серийный номер колонки ABC123…\n",
                "USB ABC123… -> SECOND…\n",
                "ERROR [скрыто]/boot_a.img",
            )
        );
    }

    #[test]
    fn log_masks_personal_values_without_dropping_diagnostics() {
        let raw = concat!(
            "12:23:34.567 INFO  FW_VERSION=44.90 192.0.2.1:5555 aa:bb:cc:dd:ee:ff\n",
            "12:23:34.568 ERROR C:\\Users\\Private Name\\logs\\driver.txt\n",
            "   /Users/alice/capsula/backup.json /home/bob/firmware.img\n",
            "SSID=\"test network\" psk=secret CAPSULA_WIFI_PASSWORD='my password'\n",
            "серийный номер колонки 0099887766554433\n",
        );
        let log = LogMask::default().apply(raw);
        for private in [
            "192.0.2.1",
            "aa:bb",
            "Private",
            "Name",
            "alice",
            "bob",
            "test network",
            "secret",
            "my password",
            "0099887766554433",
        ] {
            assert!(!log.contains(private), "{log}");
        }
        for detail in [
            "12:23:34.567 INFO  FW_VERSION=44.90",
            ":5555",
            "ERROR",
            "driver.txt",
            "backup.json",
            "firmware.img",
            "009988…",
        ] {
            assert!(log.contains(detail), "{log}");
        }
        assert_eq!(log.lines().count(), raw.lines().count());
    }
}
