//! Backup catalog v2: the unified completed-backup manifest
//! (`backup/<model>/<serial>/backup.json`) shared by both platforms, its atomic
//! publication, verification and lookup.
//!
//! An unfinished capture is platform-specific. A published catalog is
//! never replaced just because it is unreadable or belongs to another device.

use crate::backup_store::{
    StoreError, check_size, dir_name, file_sha256, read_verified, safe_capture_name,
};
use crate::model::Model;
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The manifest file name inside a backup directory.
pub const MANIFEST: &str = "backup.json";

pub const FORMAT: u32 = 2;

/// On-disk v2 field. Old partial manifests are recognised only to explain
/// why their directory cannot be used or replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Everything captured intact.
    Complete,
    #[serde(rename = "partial")]
    LegacyPartial,
}

/// One partition image of the capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageEntry {
    /// The partition as the platform calls it (userdata / data / ...).
    pub partition: String,
    /// File name inside the backup directory.
    pub file: String,
    pub sha256: String,
    pub size: u64,
    /// Required by v2. A false value invalidates the entire backup.
    pub complete: bool,
}

/// A non-image file of the capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub file: String,
    pub sha256: String,
    pub size: u64,
    /// What the file is: gpt, partition-table, serial, env, dtb,
    /// reserved, nand-raw, ...
    pub role: String,
}

/// The unified manifest in `backup/<model>/<serial>/backup.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format: u32,
    pub model: Model,
    /// Speaker serial number as stored in the directory name.
    pub serial: String,
    pub created_utc: String,
    pub tool_version: String,
    pub status: Status,
    /// Retained for compatibility with the v2 format.
    pub notes: Vec<String>,
    pub images: Vec<ImageEntry>,
    pub extras: Vec<FileEntry>,
}

impl BackupManifest {
    /// Platform inventory checks additionally enforce the expected partition set.
    pub fn ensure_complete(&self) -> anyhow::Result<()> {
        ensure!(self.format == FORMAT, "не тот формат: {}", self.format);
        ensure!(
            self.status == Status::Complete
                && !self.images.is_empty()
                && self.images.iter().all(|i| i.complete && i.size > 0),
            "неполный бэкап не поддерживается"
        );
        Ok(())
    }

    fn validate(&self, dir: &Path) -> Result<(), StoreError> {
        self.ensure_complete().map_err(|error| StoreError::Bad {
            path: dir.to_owned(),
            reason: error.to_string(),
        })
    }
}

/// A parsed backup directory.
#[derive(Debug, Clone)]
pub struct BackupEntry {
    pub dir: PathBuf,
    pub manifest: BackupManifest,
}

impl BackupEntry {
    fn from_manifest(dir: PathBuf, manifest: BackupManifest) -> Self {
        BackupEntry { dir, manifest }
    }

    /// A directory can be moved or replaced independently of its manifest.
    pub fn ensure_identity(&self, model: Model, serial: &str) -> anyhow::Result<()> {
        ensure!(
            self.manifest.model == model && self.manifest.serial == dir_name(serial),
            "бэкап принадлежит другой колонке"
        );
        Ok(())
    }

    /// Verify every file against the manifest (streamed SHA256).
    pub fn verify(&self) -> Result<(), StoreError> {
        self.manifest.validate(&self.dir)?;
        for img in &self.manifest.images {
            check(&self.dir, &img.file, &img.sha256, img.size)?;
        }
        for x in &self.manifest.extras {
            check(&self.dir, &x.file, &x.sha256, x.size)?;
        }
        Ok(())
    }

    /// Require rollback coverage without exposing an image as a patch source.
    pub fn require_rollback_image(&self, partition: &str) -> anyhow::Result<()> {
        self.intact_image(partition).map(drop)
    }

    fn intact_image(&self, partition: &str) -> anyhow::Result<&ImageEntry> {
        self.manifest.ensure_complete()?;
        let mut images = self
            .manifest
            .images
            .iter()
            .filter(|i| i.partition == partition);
        let img = images
            .next()
            .with_context(|| format!("нет раздела {partition}"))?;
        ensure!(images.next().is_none(), "повторный раздел {partition}");
        Ok(img)
    }

    /// Read and verify just the files needed for offline inspection.
    pub fn read_image(&self, partition: &str, limit: u64) -> anyhow::Result<Vec<u8>> {
        let img = self.intact_image(partition)?;
        self.read_checked(&img.file, img.size, &img.sha256, limit)
    }

    pub fn read_extra(&self, role: &str, limit: u64) -> anyhow::Result<Vec<u8>> {
        let mut files = self.manifest.extras.iter().filter(|x| x.role == role);
        let x = files.next().with_context(|| format!("нет файла {role}"))?;
        ensure!(files.next().is_none(), "повторный файл {role}");
        self.read_checked(&x.file, x.size, &x.sha256, limit)
    }

    fn read_checked(
        &self,
        name: &str,
        size: u64,
        hash: &str,
        limit: u64,
    ) -> anyhow::Result<Vec<u8>> {
        ensure!(size <= limit, "слишком большой файл {name}");
        safe_capture_name(name)?;
        read_verified(&self.dir.join(name), size, hash)
    }

    /// Total bytes of all recorded files (what a UI shows as the
    /// backup size).
    pub fn total_bytes(&self) -> u64 {
        self.manifest
            .images
            .iter()
            .map(|i| i.size)
            .chain(self.manifest.extras.iter().map(|x| x.size))
            .sum()
    }
}

/// The same speaker's directory may contain a newer capture since the prompt.
pub fn delete(confirmed: &BackupEntry, model: Model, serial: &str) -> anyhow::Result<()> {
    let current = read_for(&confirmed.dir, model, serial)?;
    ensure!(
        current.manifest == confirmed.manifest,
        "Бэкап изменился. Проверьте копию и подтвердите удаление заново."
    );
    std::fs::remove_dir_all(&confirmed.dir)?;
    Ok(())
}

fn check(dir: &Path, file: &str, sha256: &str, size: u64) -> Result<(), StoreError> {
    safe_capture_name(file)?;
    let path = dir.join(file);
    check_size(&path, size)?;
    if !file_sha256(&path)?.eq_ignore_ascii_case(sha256) {
        return Err(StoreError::Checksum(format!("SHA256 не сошёлся: {file}")));
    }
    Ok(())
}

/// Publish a manifest as `backup.json` atomically (tmp + rename) and
/// return the entry. This is the LAST step of a capture: until it
/// succeeds, the directory is not a v2 backup.
pub fn publish(dir: &Path, manifest: BackupManifest) -> Result<BackupEntry, StoreError> {
    manifest.validate(dir)?;
    let json = serde_json::to_vec_pretty(&manifest).map_err(|e| StoreError::Bad {
        path: dir.to_path_buf(),
        reason: format!("сериализация: {e}"),
    })?;
    let tmp = dir.join(format!("{MANIFEST}.tmp"));
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, dir.join(MANIFEST))?;
    Ok(BackupEntry::from_manifest(dir.to_path_buf(), manifest))
}

/// A missing publication permits identifying an unfinished attempt. Damaged,
/// foreign or inaccessible files must never be treated as an empty slot.
pub fn published(dir: &Path, model: Model, serial: &str) -> anyhow::Result<Option<BackupEntry>> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => ensure!(meta.is_dir(), "некорректный каталог бэкапа"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let path = dir.join(MANIFEST);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => ensure!(
            meta.is_file() && meta.len() <= 1024 * 1024,
            "некорректный backup.json"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let entry = read_manifest(dir)?;
    entry.ensure_identity(model, serial)?;
    Ok(Some(entry))
}

/// Read a v2 manifest alone, e.g. for an offline diagnostic tool.
pub fn read(dir: &Path) -> Option<BackupEntry> {
    read_manifest(dir).ok()
}

fn read_manifest(dir: &Path) -> anyhow::Result<BackupEntry> {
    let raw = std::fs::read(dir.join(MANIFEST)).context("не удалось прочитать backup.json")?;
    let manifest: BackupManifest =
        serde_json::from_slice(&raw).context("не удалось разобрать backup.json")?;
    manifest.ensure_complete()?;
    Ok(BackupEntry::from_manifest(dir.to_path_buf(), manifest))
}

/// Require the published backup of the requested speaker.
pub fn read_for(dir: &Path, model: Model, serial: &str) -> anyhow::Result<BackupEntry> {
    published(dir, model, serial)?.context("нет опубликованного бэкапа этой колонки")
}

/// The v2 entry of one column's backup directory, or None when the
/// column has no completed v2 backup. The layout is per-model
/// (`backup/<model>/<serial>/`): serial numbers from different platforms may
/// collide.
pub fn open(root: &Path, model: Model, serial: &str) -> Option<BackupEntry> {
    read_for(
        &root.join(model.name()).join(dir_name(serial)),
        model,
        serial,
    )
    .ok()
}

/// All v2 backups under a root directory (`backup/`), oldest first.
pub fn scan(root: &Path) -> Vec<BackupEntry> {
    let mut out = Vec::new();
    for model in Model::ALL {
        let Ok(rd) = std::fs::read_dir(root.join(model.name())) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir()
                && let Some(serial) = p.file_name().and_then(|n| n.to_str())
                && let Ok(entry) = read_for(&p, *model, serial)
            {
                out.push(entry);
            }
        }
    }
    out.sort_by(|a, b| a.manifest.created_utc.cmp(&b.manifest.created_utc));
    out
}
