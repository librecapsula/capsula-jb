//! The ext4 userdata overlay builder: base image + overlay files -> a
//! partition image ready to flash. The filesystem is modified in place
//! with ext4-lwext4 (an lwext4 wrapper): mount a copy, write the files,
//! unmount, then re-read and verify the result.
//!
//! The stock rockchip firmware mounts userdata as ext2 at /data and
//! uses /data/overlay/upper as the overlayfs upper layer over the
//! read-only rootfs. Files placed at /overlay/upper/* inside the
//! partition appear at the root of the running system; a factory reset
//! wipes /data and reverts the jailbreak.
//!
//! userdata is not signed and can be rewritten freely — it is the only
//! partition the tool writes.

use ext4_lwext4::{Ext4Fs, FileBlockDevice, MemoryBlockDevice, MkfsOptions, OpenFlags};
use jb_core::overlay::{
    LAYOUT_DIRS, MARKER_PATH, MAX_MARKER_SIZE, MAX_WIFI_CONFIG, Overlay, OverlayFile, WIFI_CONFIG,
    WifiConfigError,
};
use jb_core::progress::{Progress, ProgressFn};
use std::path::Path;

/// Inspect the live image in memory without mounting a writable copy.
pub(crate) fn read_marker(image: Vec<u8>) -> anyhow::Result<Option<Vec<u8>>> {
    let device = MemoryBlockDevice::from_vec(image, crate::gpt::LBA_SIZE as u32);
    let fs = Ext4Fs::mount(device, true)?;
    let meta = match fs.metadata(MARKER_PATH) {
        Ok(meta) => meta,
        Err(ext4_lwext4::Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        meta.is_file() && meta.size <= MAX_MARKER_SIZE,
        "некорректный маркер"
    );
    let mut data = vec![0; meta.size as usize];
    std::io::Read::read_exact(&mut fs.open(MARKER_PATH, OpenFlags::READ)?, &mut data)?;
    Ok(Some(data))
}

#[derive(Debug, thiserror::Error)]
pub enum UserDataError {
    /// The dump did not mount as ext2/3/4 — raw or unknown format.
    #[error(
        "userdata не смонтировался как ext2/3/4: {0}.\n  если раздел на колонке не отформатирован — запустите с --format-userdata"
    )]
    NotExt(String),
    #[error("не хватает места в userdata: {0}")]
    NoSpace(String),
    #[error("файл {path} не совпал после записи")]
    Verify { path: String },
    #[error(transparent)]
    Wifi(#[from] WifiConfigError),
    #[error(transparent)]
    Fs(#[from] ext4_lwext4::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Build the userdata image with the overlay.
///
/// - `dump` — the dumped partition (never modified; work happens on a copy);
/// - `out` — where to put the result (`work/userdata.img`);
/// - `fresh` — format a clean ext2 instead of patching the dump;
/// - `part_size` — partition size in bytes (used by `fresh`).
pub fn build_image(
    dump: &Path,
    out: &Path,
    fresh: bool,
    part_size: u64,
    overlay: &Overlay,
    progress: ProgressFn,
) -> Result<(), UserDataError> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !fresh
        && let (Ok(a), Ok(b)) = (std::fs::canonicalize(dump), std::fs::canonicalize(out))
        && a == b
    {
        return Err(UserDataError::NotExt(
            "пути дампа и результата совпадают — дамп не модифицируется".into(),
        ));
    }
    let device = if fresh {
        progress(Progress::Step(format!(
            "userdata: собираю с нуля (чистый ext2, {} байт)",
            part_size
        )));
        let device = FileBlockDevice::create(out, part_size)?;
        ext4_lwext4::mkfs(device, &MkfsOptions::ext2())?;
        FileBlockDevice::open(out)?
    } else {
        progress(Progress::Step(format!(
            "userdata: беру за основу бэкап {}",
            dump.display()
        )));
        std::fs::copy(dump, out)?;
        FileBlockDevice::open(out)?
    };

    let fs = Ext4Fs::mount(device, false).map_err(|e| UserDataError::NotExt(e.to_string()))?;
    for dir in LAYOUT_DIRS {
        mkdir_all(&fs, Path::new(dir))?;
    }
    let wifi = match &overlay.wifi {
        Some(network) => Some(network.file(&saved_wifi(&fs)?)?),
        None => None,
    };
    let files = overlay.files.iter().chain(&wifi);
    for f in files.clone() {
        write_file(&fs, f).map_err(|e| no_space(e, &f.path))?;
        progress(Progress::Step(format!(
            "userdata: добавляю {} ({} байт)",
            f.path,
            f.data.len()
        )));
    }
    let _ = fs.sync();
    fs.umount()?;

    verify(out, files)?;
    progress(Progress::Step("userdata: проверка пройдена".into()));
    Ok(())
}

/// Only a missing file is equivalent to an unconfigured speaker.
fn saved_wifi(fs: &Ext4Fs) -> Result<Vec<u8>, UserDataError> {
    let meta = match fs.metadata(WIFI_CONFIG) {
        Ok(meta) => meta,
        Err(ext4_lwext4::Error::NotFound(_)) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if !meta.is_file() || meta.size > MAX_WIFI_CONFIG {
        return Err(WifiConfigError::Invalid.into());
    }
    let mut saved = Vec::new();
    let mut file = fs.open(WIFI_CONFIG, OpenFlags::READ)?;
    if file.read_to_end(&mut saved)? as u64 != meta.size {
        return Err(WifiConfigError::Invalid.into());
    }
    Ok(saved)
}

/// Wrap out-of-space conditions into a clear error.
fn no_space(e: UserDataError, path: &str) -> UserDataError {
    match e {
        UserDataError::Fs(ext4_lwext4::Error::NoSpace) => {
            UserDataError::NoSpace(format!("{path} не влезает в раздел"))
        }
        other => other,
    }
}

/// Write one file: create the missing directories, rewrite the content,
/// set the mode and the owner.
fn write_file(fs: &Ext4Fs, f: &OverlayFile) -> Result<(), UserDataError> {
    mkdir_all(fs, Path::new(&f.path).parent().unwrap_or(Path::new("/")))?;
    let mut file = fs.open(
        &f.path,
        OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::TRUNCATE,
    )?;
    file.write_all(&f.data)?;
    file.sync()?;
    drop(file);
    fs.set_permissions(&f.path, f.mode)?;
    fs.set_owner(&f.path, 0, 0)?;
    Ok(())
}

fn mkdir_all(fs: &Ext4Fs, dir: &Path) -> Result<(), UserDataError> {
    let mut cur = String::new();
    for comp in dir.components() {
        use std::path::Component;
        let comp = match comp {
            Component::RootDir | Component::Prefix(_) => continue,
            Component::Normal(c) => c.to_string_lossy().into_owned(),
            other => {
                return Err(UserDataError::NotExt(format!(
                    "неожидаемый путь: {other:?}"
                )));
            }
        };
        cur.push('/');
        cur.push_str(&comp);
        if !fs.is_dir(&cur)
            && let Err(e) = fs.mkdir(&cur, 0o755)
            && !matches!(e, ext4_lwext4::Error::AlreadyExists(_))
        {
            return Err(e.into());
        }
    }
    Ok(())
}

/// Re-read the result read-only and compare every file.
fn verify<'a>(
    out: &Path,
    files: impl Iterator<Item = &'a OverlayFile>,
) -> Result<(), UserDataError> {
    let device = FileBlockDevice::open_read_only(out)?;
    let fs = Ext4Fs::mount(device, true).map_err(|e| UserDataError::NotExt(e.to_string()))?;
    for f in files {
        let mut buf = Vec::new();
        let mut file = fs.open(&f.path, OpenFlags::READ)?;
        file.read_to_end(&mut buf)?;
        if buf != f.data {
            return Err(UserDataError::Verify {
                path: f.path.clone(),
            });
        }
        let meta = fs.metadata(&f.path)?;
        if meta.mode & 0o777 != f.mode {
            return Err(UserDataError::Verify {
                path: f.path.clone(),
            });
        }
    }
    let _ = fs.umount();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Parallel mounts conflict inside lwext4.
    static LWEXT4_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn reads_only_the_live_ext2_marker_even_without_adbd() {
        let _guard = LWEXT4_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("userdata.img");
        let marker = b"capsula-jb userspace 2026-01-03T00:00:00Z version=1.2.3\n";
        let mut overlay = Overlay::default();
        let file = |path: &str, data: Vec<u8>| OverlayFile {
            path: path.into(),
            data,
            mode: 0o644,
        };
        overlay
            .files
            .push(file("/overlay/upper/etc/jailbreak.old", marker.to_vec()));
        let inspect = |overlay: &Overlay| {
            build_image(
                Path::new(""),
                &image,
                true,
                4 * 1024 * 1024,
                overlay,
                &|_| {},
            )
            .unwrap();
            read_marker(std::fs::read(&image).unwrap())
        };
        assert_eq!(inspect(&overlay).unwrap(), None);
        overlay
            .files
            .push(file("/overlay/upper/etc/jailbreak", marker.to_vec()));
        assert_eq!(
            inspect(&overlay).unwrap().as_deref(),
            Some(marker.as_slice())
        );
        overlay.files.last_mut().unwrap().data = vec![0; MAX_MARKER_SIZE as usize + 1];
        assert!(inspect(&overlay).is_err());
    }

    #[test]
    fn fresh_overlay_can_be_repatched_without_modifying_the_backup() {
        let _guard = LWEXT4_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.img");
        let out = dir.path().join("userdata.img");
        let size = 4 * 1024 * 1024;
        let mut files = Overlay::new("original".into(), &Default::default());
        files.wifi = Some(jb_core::overlay::WifiNetwork::new("old", "password").unwrap());
        build_image(&out, &base, true, size, &files, &|_| {}).unwrap();
        assert_eq!(base.metadata().unwrap().len(), size);
        let before = jb_core::backup_store::file_sha256(&base).unwrap();

        // Replacing an existing file must also truncate the old contents.
        let mut updated = Overlay::new("new".into(), &Default::default());
        updated.wifi = Some(jb_core::overlay::WifiNetwork::new("new", "password").unwrap());
        build_image(&base, &out, false, size, &updated, &|_| {}).unwrap();
        assert_eq!(jb_core::backup_store::file_sha256(&base).unwrap(), before);
        let dev = FileBlockDevice::open_read_only(&out).unwrap();
        let fs = Ext4Fs::mount(dev, true).unwrap();
        assert!(fs.is_dir("/overlay/work"));
        assert!(fs.is_file("/overlay/upper/usr/bin/adbd"));
        let mut config = String::new();
        fs.open(WIFI_CONFIG, OpenFlags::READ)
            .unwrap()
            .read_to_string(&mut config)
            .unwrap();
        assert!(config.contains("ssid=6f6c64\n") && config.contains("ssid=6e6577\n"));
        assert!(config.contains("priority=1\n") && config.contains("priority=2\n"));
        let mut marker = String::new();
        fs.open("/overlay/upper/etc/jailbreak", OpenFlags::READ)
            .unwrap()
            .read_to_string(&mut marker)
            .unwrap();
        assert_eq!(marker, "new");
        fs.umount().unwrap();
    }

    #[test]
    fn garbage_dump_is_rejected_without_formatting_it() {
        let _guard = LWEXT4_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("dump.img");
        std::fs::write(&dump, vec![0xffu8; 1024 * 1024]).unwrap();
        let out = dir.path().join("out.img");
        let err = build_image(&dump, &out, false, 0, &Overlay::default(), &|_| {}).unwrap_err();
        assert!(matches!(err, UserDataError::NotExt(_)), "{err}");
    }
}
