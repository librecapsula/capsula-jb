//! Backup catalog v2: the unified completed-backup manifest
//! (`backup/<model>/<serial>/backup.json`) shared by both platforms, its atomic
//! publication, verification and lookup.
//!
//! Old (pre-v2) backup directories are NOT read and NOT migrated — a
//! capture is simpler to re-take than to trust: the catalog ignores
//! them, the platform re-dumps into the same directory and publishes
//! v2 over it.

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

/// The overall capture state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Everything captured intact.
    Complete,
    /// Captured with caveats (the first-generation 0xCC mask, amlogic
    /// bad blocks). Only intact images can be restored.
    Partial,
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
    /// The image content is fully intact (false = the platform knows
    /// part of it is garbage/short: masked or shortened partitions).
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
    /// Human caveats for partial captures (shown by UIs).
    pub notes: Vec<String>,
    pub images: Vec<ImageEntry>,
    pub extras: Vec<FileEntry>,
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

    /// Verify every file against the manifest (streamed SHA256). This
    /// is the gate before a capture becomes the base of the only copy
    /// or gets restored.
    pub fn verify(&self) -> Result<(), StoreError> {
        for img in &self.manifest.images {
            check(&self.dir, &img.file, &img.sha256, img.size)?;
        }
        for x in &self.manifest.extras {
            check(&self.dir, &x.file, &x.sha256, x.size)?;
        }
        Ok(())
    }

    /// Select a patch base from a verified capture. A partial backup may
    /// be restored selectively but cannot be the base for a new image.
    pub fn patch_base(&self, partition: &str) -> anyhow::Result<PathBuf> {
        ensure!(
            self.manifest.status == Status::Complete,
            "для прошивки нужен полный бэкап"
        );
        let img = self.intact_image(partition)?;
        Ok(self.dir.join(&img.file))
    }

    fn intact_image(&self, partition: &str) -> anyhow::Result<&ImageEntry> {
        let mut images = self
            .manifest
            .images
            .iter()
            .filter(|i| i.partition == partition);
        let img = images
            .next()
            .with_context(|| format!("нет раздела {partition}"))?;
        ensure!(
            img.complete && images.next().is_none(),
            "неполный или повторный раздел {partition}"
        );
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

/// Re-open the confirmed directory before deletion. It may now contain a
/// different device's backup or an unfinished capture.
pub fn delete(dir: &Path, model: Model, serial: &str) -> anyhow::Result<()> {
    read_for(dir, model, serial)?;
    std::fs::remove_dir_all(dir)?;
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
    if manifest.format != FORMAT {
        return Err(StoreError::Bad {
            path: dir.to_path_buf(),
            reason: format!("не тот формат: {}", manifest.format),
        });
    }
    let json = serde_json::to_vec_pretty(&manifest).map_err(|e| StoreError::Bad {
        path: dir.to_path_buf(),
        reason: format!("сериализация: {e}"),
    })?;
    let tmp = dir.join(format!("{MANIFEST}.tmp"));
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, dir.join(MANIFEST))?;
    Ok(BackupEntry::from_manifest(dir.to_path_buf(), manifest))
}

/// Read a v2 backup directory. None = no (readable) `backup.json` —
/// in particular, every pre-v2 layout counts as "no backup".
pub fn read(dir: &Path) -> Option<BackupEntry> {
    let raw = std::fs::read(dir.join(MANIFEST)).ok()?;
    let manifest: BackupManifest = serde_json::from_slice(&raw).ok()?;
    (manifest.format == FORMAT).then(|| BackupEntry::from_manifest(dir.to_path_buf(), manifest))
}

/// Require the manifest to identify the requested speaker.
pub(crate) fn read_for(dir: &Path, model: Model, serial: &str) -> anyhow::Result<BackupEntry> {
    let entry = read(dir).context("не удалось открыть backup.json")?;
    entry.ensure_identity(model, serial)?;
    Ok(entry)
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
                && let Some(entry) = read(&p)
            {
                out.push(entry);
            }
        }
    }
    out.sort_by(|a, b| a.manifest.created_utc.cmp(&b.manifest.created_utc));
    out
}
