//! One line so the post-reboot ADB check can match this particular write.
use anyhow::{Context, Result, ensure};
use std::fmt;

pub const MARKER_PATH: &str = "/overlay/upper/etc/jailbreak";
pub const MAX_MARKER_SIZE: u64 = 256;
const PREFIX: &str = "capsula-jb userspace ";
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn overlay_marker() -> String {
    format!(
        "{PREFIX}{} version={VERSION}\n",
        crate::format::utc_now_iso()
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JailbreakStatus {
    NotFound,
    /// Earlier releases wrote only the installation time.
    Legacy,
    Current,
    Different(String),
    /// The data filesystem or the file itself could not be decoded.
    Unknown,
}

impl JailbreakStatus {
    /// A different marker may belong to a newer release or another build.
    pub fn available_update(&self) -> Option<&'static str> {
        let Self::Different(version) = self else {
            return None;
        };
        let installed = semver::Version::parse(version).ok()?;
        let bundled = semver::Version::parse(VERSION).ok()?;
        installed
            .cmp_precedence(&bundled)
            .is_lt()
            .then_some(VERSION)
    }

    /// Decode only the file reachable at MARKER_PATH. Stale blocks can
    /// contain an older marker even after a reset. Keep decoding failures
    /// separate from both a missing file and a failed USB transfer.
    pub fn inspect(
        read: impl FnOnce() -> Result<Option<Vec<u8>>> + std::panic::UnwindSafe,
    ) -> Self {
        let result = std::panic::catch_unwind(read)
            .unwrap_or_else(|_| Err(anyhow::anyhow!("ошибка разбора образа данных")))
            .and_then(|bytes| match bytes {
                None => Ok(Self::NotFound),
                Some(data) => Self::parse(&data),
            });
        result.unwrap_or_else(|error| {
            log::warn!("Не удалось прочитать {MARKER_PATH}: {error:#}");
            Self::Unknown
        })
    }

    fn parse(data: &[u8]) -> Result<Self> {
        ensure!(
            data.len() as u64 <= MAX_MARKER_SIZE,
            "слишком большой маркер"
        );
        let mut lines = std::str::from_utf8(data)?.lines();
        let payload = lines
            .next()
            .and_then(|line| line.strip_prefix(PREFIX))
            .context("неизвестный маркер")?;
        ensure!(lines.next().is_none(), "лишние строки в маркере");
        let pattern = b"0000-00-00T00:00:00Z";
        let (timestamp, suffix) = payload
            .split_at_checked(pattern.len())
            .context("нет даты установки")?;
        ensure!(
            timestamp
                .bytes()
                .zip(pattern)
                .all(|(byte, &expected)| match expected {
                    b'0' => byte.is_ascii_digit(),
                    _ => byte == expected,
                }),
            "неверный формат даты установки"
        );
        if suffix.is_empty() {
            return Ok(Self::Legacy);
        }
        let version = suffix
            .strip_prefix(" version=")
            .context("неизвестный формат маркера")?;
        ensure!(
            semver::Version::parse(version).is_ok(),
            "неверная версия джейлбрейка"
        );
        Ok(if version == VERSION {
            Self::Current
        } else {
            Self::Different(version.into())
        })
    }
}

impl fmt::Display for JailbreakStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("Джейлбрейк не найден."),
            Self::Legacy => f.write_str(
                "Джейлбрейк установлен, версия неизвестна. Рекомендую повторить установку.",
            ),
            Self::Current => write!(
                f,
                "Джейлбрейк v{VERSION} актуален. Повторная установка не требуется."
            ),
            Self::Different(version) => {
                write!(f, "Установлен джейлбрейк v{version}.")?;
                if let Some(target) = self.available_update() {
                    write!(f, " Можно обновить до v{target}.")?;
                }
                Ok(())
            }
            Self::Unknown => f.write_str("Не удалось проверить наличие джейлбрейка."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_keeps_the_write_time_and_compares_exact_app_versions() {
        let current = overlay_marker();
        assert!(current.ends_with(concat!(" version=", env!("CARGO_PKG_VERSION"), "\n")));
        assert_eq!(current.lines().count(), 1);
        assert_eq!(
            JailbreakStatus::parse(current.as_bytes()).unwrap(),
            JailbreakStatus::Current
        );
        let old = "capsula-jb userspace 2026-01-03T00:00:00Z";
        for (suffix, status) in [
            ("", JailbreakStatus::Legacy),
            (" version=0.0.1", JailbreakStatus::Different("0.0.1".into())),
            (
                " version=99.0.0-rc.1",
                JailbreakStatus::Different("99.0.0-rc.1".into()),
            ),
            (" version=bad", JailbreakStatus::Unknown),
            (" version=1.2.3\nother", JailbreakStatus::Unknown),
        ] {
            let data = format!("{old}{suffix}\n");
            assert_eq!(
                JailbreakStatus::inspect(|| Ok(Some(data.into_bytes()))),
                status
            );
        }
    }

    #[test]
    fn only_older_jailbreaks_have_an_update() {
        use JailbreakStatus::*;
        for (status, target) in [
            (Different("0.1.5".into()), Some(VERSION)),
            (Different("99.0.0".into()), None),
            (Different(format!("{VERSION}+local")), None),
            (Current, None),
            (Legacy, None),
            (Unknown, None),
            (NotFound, None),
        ] {
            assert_eq!(status.available_update(), target, "{status:?}");
        }
    }

    #[test]
    fn missing_marker_and_unreadable_data_are_distinct() {
        assert_eq!(
            JailbreakStatus::inspect(|| Ok(None)),
            JailbreakStatus::NotFound
        );
        assert_eq!(
            JailbreakStatus::inspect(|| anyhow::bail!("bad image")),
            JailbreakStatus::Unknown
        );
        for data in [
            b"".as_slice(),
            b"other tool",
            b"capsula-jb userspace ",
            b"\xff",
        ] {
            assert_eq!(
                JailbreakStatus::inspect(|| Ok(Some(data.to_vec()))),
                JailbreakStatus::Unknown
            );
        }
    }
}
