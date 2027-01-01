//! Backup lifecycle shared by the device session and the offline catalog.
//! A failed attempt is never reused. Only verified directories become visible.

use crate::backup_catalog::{self, BackupEntry};
use crate::backup_store::{CaptureDirectory, dir_name};
use crate::model::Model;
use crate::scenario::BackupState;
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

/// Marks a failed check of a published backup, independently of the command.
/// A mismatch with the live target does not invalidate the local files.
#[derive(Debug, thiserror::Error)]
#[error("бэкап не прошёл проверку")]
pub struct InvalidBackup;

/// A valid capture may not fit this target. It stays available offline.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct IncompatibleLayout(pub &'static str);

/// Offline hooks. Inspection checks identity and inventory without streaming
/// partition images. Verification also checks all recorded data.
pub struct Format {
    pub model: Model,
    pub check_incomplete: fn(&Path, &str) -> Result<()>,
    pub inspect: fn(&BackupEntry, &str) -> Result<()>,
    pub verify: fn(&BackupEntry) -> Result<()>,
}

enum Found {
    Empty,
    Incomplete,
    Published(BackupEntry),
}

impl Format {
    fn lookup(&self, dir: &Path, serial: &str) -> Result<Found> {
        if let Some(entry) = backup_catalog::published(dir, self.model, serial)? {
            (self.inspect)(&entry, serial)?;
            return Ok(Found::Published(entry));
        }
        if !dir.try_exists()? {
            return Ok(Found::Empty);
        }
        // An unknown directory is never a request to start from scratch.
        (self.check_incomplete)(dir, serial)?;
        Ok(Found::Incomplete)
    }

    /// Show what the next operation will do, without modifying the directory.
    pub fn state(&self, parent: &Path, serial: &str) -> BackupState {
        let dir = parent.join(dir_name(serial));
        let result = self.lookup(&dir, serial).map(|found| match found {
            Found::Empty => BackupState::None,
            Found::Incomplete => BackupState::Incomplete,
            Found::Published(entry) => BackupState::Complete { dir: entry.dir },
        });
        BackupState::checked(dir, result)
    }

    /// Backup and normal flash use exactly the same transitions. An error
    /// checking a published backup is terminal, even if a checkpoint remains.
    pub fn ensure(
        &self,
        parent: &Path,
        serial: &str,
        capture: impl FnOnce(&Path) -> Result<BackupEntry>,
    ) -> Result<BackupEntry> {
        let name = dir_name(serial);
        let dir = parent.join(&name);
        match self.lookup(&dir, serial).context(InvalidBackup)? {
            Found::Published(entry) => {
                (self.verify)(&entry).context(InvalidBackup)?;
                log::info!("Бэкап проверен. {}", dir.display());
                return Ok(entry);
            }
            Found::Incomplete => CaptureDirectory::open(&dir)?.archive_failed()?,
            Found::Empty => {}
        }
        let work = crate::backup_store::private_tempdir(parent, ".capture-")?;
        let source = work.path().join(name);
        log::info!("Создаю новый бэкап.");
        let mut entry = capture(&source)?;
        self.check_publication(&source, serial, &entry)?;
        ensure!(!dir.try_exists()?, "каталог бэкапа уже занят");
        std::fs::rename(&source, &dir).context("публикация проверенного бэкапа")?;
        entry.dir = dir;
        log::info!("Бэкап создан и проверен. {}", entry.dir.display());
        Ok(entry)
    }

    /// Read-only operations cannot start, finish or archive a capture.
    pub fn existing(&self, parent: &Path, serial: &str) -> Result<BackupEntry> {
        let dir = parent.join(dir_name(serial));
        let Found::Published(entry) = self.lookup(&dir, serial).context(InvalidBackup)? else {
            anyhow::bail!("нет завершённого бэкапа этой колонки");
        };
        Ok(entry)
    }

    pub fn verified_existing(&self, parent: &Path, serial: &str) -> Result<BackupEntry> {
        let entry = self.existing(parent, serial)?;
        (self.verify)(&entry).context(InvalidBackup)?;
        Ok(entry)
    }

    pub fn parent(&self) -> PathBuf {
        Path::new("backup").join(self.model.name())
    }

    /// Bind newly captured data to this invocation before exposing it to
    /// the session. A published inventory cannot be swapped unnoticed.
    fn check_publication(&self, dir: &Path, serial: &str, entry: &BackupEntry) -> Result<()> {
        ensure!(
            entry.dir == dir
                && backup_catalog::read_for(dir, self.model, serial)?.manifest == entry.manifest,
            "изменился каталог бэкапа во время снятия"
        );
        Ok(())
    }
}
