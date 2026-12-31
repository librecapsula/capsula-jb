//! Shared capture file names, streaming checksums and checkpoint files.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("Не совпала контрольная сумма SHA256 файла {0}.")]
    Checksum(String),
    #[error("файл {path}: {reason}")]
    Bad { path: PathBuf, reason: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect()
}

/// Image file name shared by both capture formats.
pub fn image_name(idx: u32, name: &str) -> String {
    format!("{idx:02}_{}.img", sanitize(name))
}

/// A USB serial must stay a single directory component under the model.
pub fn dir_name(serial: &str) -> String {
    let name = sanitize(serial.trim());
    match name.as_str() {
        "" | "." | ".." => "unknown".into(),
        _ => name,
    }
}

/// SHA256 of a file, streamed.
pub fn file_sha256(path: &Path) -> Result<String, StoreError> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Check the file type and length before allocating a buffer or hashing.
pub(crate) fn check_size(path: &Path, size: u64) -> Result<(), StoreError> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() != size {
        return Err(StoreError::Bad {
            path: path.to_owned(),
            reason: format!("ожидался обычный файл размером {size} байт"),
        });
    }
    Ok(())
}

/// Verify the actual bytes about to be consumed, even if the image was
/// replaced while the user was answering the confirmation prompt.
pub fn read_verified(path: &Path, size: u64, sha256: &str) -> anyhow::Result<Vec<u8>> {
    check_size(path, size)?;
    let mut data = Vec::with_capacity(size.try_into()?);
    std::fs::File::open(path)?
        .take(size.saturating_add(1))
        .read_to_end(&mut data)?;
    anyhow::ensure!(
        data.len() as u64 == size
            && hex::encode(Sha256::digest(&data)).eq_ignore_ascii_case(sha256),
        "не сошлась контрольная сумма SHA256: {}",
        path.display()
    );
    Ok(data)
}

/// Capture file name check: only safe characters, no path separators
/// (capture files are written inside the capture directory and cannot
/// escape it).
pub fn safe_capture_name(name: &str) -> std::io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid capture filename",
        ));
    }
    Ok(())
}

/// Keep live data and network keys private to one operation.
pub(crate) fn private_tempdir(parent: &Path, prefix: &str) -> std::io::Result<tempfile::TempDir> {
    std::fs::create_dir_all(parent)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent)
}

/// Exclusive creation and atomic publication of checkpoint files.
pub struct CaptureDirectory {
    path: PathBuf,
}

/// mkdir with mode 0700 on unix (capture directories stay private).
#[cfg(unix)]
fn create_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_dir(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().create(path)
}

impl CaptureDirectory {
    /// Create a uniquely-named capture directory (tests and tools that
    /// need an ad-hoc capture location).
    pub fn create(parent: &Path, prefix: &str) -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        safe_capture_name(prefix)?;
        std::fs::create_dir_all(parent)?;
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..64 {
            let path = parent.join(format!(
                "{prefix}-{time}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "cannot allocate capture directory",
        ))
    }

    /// Directory with a fixed name (the per-serial backup): created only
    /// when it does not exist yet, mode 0700.
    pub fn create_with_name(parent: &Path, name: &str) -> std::io::Result<Self> {
        safe_capture_name(name)?;
        std::fs::create_dir_all(parent)?;
        let path = parent.join(name);
        create_dir(&path)?;
        Ok(Self { path })
    }

    /// Reopen the directory of an ongoing capture (the checkpoint cycle
    /// across windows: the manifest and the .partial files are the state
    /// between windows).
    pub fn open(path: &Path) -> std::io::Result<Self> {
        if !std::fs::symlink_metadata(path)?.file_type().is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "capture directory is missing",
            ));
        }
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    /// Keep a failed, identified attempt intact before restarting capture.
    /// The caller checks its checkpoint and speaker identity first.
    pub fn archive_failed(&self) -> anyhow::Result<()> {
        use anyhow::Context;
        self.require_absent(crate::backup_catalog::MANIFEST)
            .context("нельзя переместить опубликованный бэкап")?;
        let parent = self.path.parent().context("нет каталога бэкапов")?;
        let name = self.path.file_name().context("нет имени каталога")?;
        let archive = Self::create(parent, "failed")?;
        let saved = archive.path().join(name);
        std::fs::rename(&self.path, &saved)
            .context("не удалось сохранить файлы неудачной попытки")?;
        log::info!("файлы неудачной попытки сохранены в {}", saved.display());
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn create_file(&self, name: &str) -> std::io::Result<std::fs::File> {
        safe_capture_name(name)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(self.path.join(name))
    }

    pub fn write_file(&self, name: &str, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        self.require_absent(name)?;
        let partial = format!("{name}.partial");
        let mut file = self.create_file(&partial)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        self.publish_partial(&partial, name)
    }

    /// Atomic replacement (manifest.json is rewritten as the capture
    /// progresses): temp file + rename, failures clean up their temp
    /// file.
    pub fn replace_file(&self, name: &str, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        safe_capture_name(name)?;
        let temp = format!(".{name}.tmp");
        let mut file = self.create_file(&temp)?;
        let result = (|| {
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(self.path.join(&temp), self.path.join(name))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(self.path.join(&temp));
        }
        result
    }

    pub fn publish_partial(&self, partial: &str, name: &str) -> std::io::Result<()> {
        safe_capture_name(partial)?;
        self.require_absent(name)?;
        if !std::fs::symlink_metadata(self.path.join(partial))?
            .file_type()
            .is_file()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "capture source is not a regular file",
            ));
        }
        std::fs::rename(self.path.join(partial), self.path.join(name))
    }

    fn require_absent(&self, name: &str) -> std::io::Result<()> {
        safe_capture_name(name)?;
        match std::fs::symlink_metadata(self.path.join(name)) {
            Ok(_) => Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "capture file already exists",
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn device_names_stay_within_their_capture_directory() {
        assert_eq!(image_name(3, "boot/a"), "03_boot_a.img");
        assert_eq!(dir_name(" 01139EB3613ABD80\r\n"), "01139EB3613ABD80");
        assert_eq!(dir_name("../evil/serial"), ".._evil_serial");
        assert_eq!(dir_name(&"x".repeat(100)).len(), 80);
        for serial in [" ", ".", ".."] {
            assert_eq!(dir_name(serial), "unknown");
        }
    }

    #[test]
    fn capture_directories_and_files_are_exclusive() {
        let parent = tempdir().unwrap();
        let first = CaptureDirectory::create(parent.path(), "amlogic").unwrap();
        let second = CaptureDirectory::create(parent.path(), "amlogic").unwrap();
        assert_ne!(first.path(), second.path());
        first.write_file("boot.bin", b"old").unwrap();
        assert!(first.write_file("boot.bin", b"new").is_err());
        assert_eq!(
            std::fs::read(first.path().join("boot.bin")).unwrap(),
            b"old"
        );
    }

    #[test]
    fn capture_manifest_replace_is_atomic_and_reusable() {
        let parent = tempdir().unwrap();
        let capture = CaptureDirectory::create(parent.path(), "amlogic").unwrap();
        capture.replace_file("manifest.json", b"running").unwrap();
        capture.replace_file("manifest.json", b"failed").unwrap();
        assert_eq!(
            std::fs::read(capture.path().join("manifest.json")).unwrap(),
            b"failed"
        );
        assert_eq!(std::fs::read_dir(capture.path()).unwrap().count(), 1);
    }

    #[test]
    fn capture_filenames_cannot_escape_directory() {
        let parent = tempdir().unwrap();
        let capture = CaptureDirectory::create(parent.path(), "amlogic").unwrap();
        for name in [
            "",
            ".",
            "..",
            "../outside",
            "/absolute",
            "nested/file",
            "windows\\file",
        ] {
            assert_eq!(
                capture.create_file(name).unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(std::fs::read_dir(capture.path()).unwrap().count(), 0);
    }

    #[test]
    fn capture_partial_publish_never_clobbers_existing_file() {
        use std::io::Write;
        let parent = tempdir().unwrap();
        let capture = CaptureDirectory::create(parent.path(), "amlogic").unwrap();
        capture.write_file("boot.bin", b"old").unwrap();
        let mut file = capture.create_file("boot.bin.partial").unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        assert!(
            capture
                .publish_partial("boot.bin.partial", "boot.bin")
                .is_err()
        );
        assert_eq!(
            std::fs::read(capture.path().join("boot.bin")).unwrap(),
            b"old"
        );
        assert_eq!(
            std::fs::read(capture.path().join("boot.bin.partial")).unwrap(),
            b"new"
        );
    }

    #[test]
    fn capture_failed_manifest_replace_cleans_only_its_temp_file() {
        let parent = tempdir().unwrap();
        let capture = CaptureDirectory::create(parent.path(), "amlogic").unwrap();
        std::fs::create_dir(capture.path().join("manifest.json")).unwrap();
        assert!(capture.replace_file("manifest.json", b"complete").is_err());
        assert!(capture.path().join("manifest.json").is_dir());
        assert!(!capture.path().join(".manifest.json.tmp").exists());
    }
}
