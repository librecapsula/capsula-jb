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
//! Other partitions are handled separately by the OTA and restore paths.

use ext4_lwext4::{Ext4Fs, FileBlockDevice, MemoryBlockDevice, MkfsOptions, OpenFlags};
use jb_core::overlay::{
    LAYOUT_DIRS, MARKER_PATH, MAX_MARKER_SIZE, MAX_WIFI_CONFIG, Overlay, OverlayFile, WIFI_CONFIG,
    WifiConfigError, obsolete_overrides,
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
    #[error("размер образа userdata не совпал с размером раздела")]
    Size,
    #[error("некорректная разметка нового образа ext2")]
    Ext2Layout,
    #[error(transparent)]
    Wifi(#[from] WifiConfigError),
    #[error(transparent)]
    Fs(#[from] ext4_lwext4::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// lwext4 mkfs counts a partial final group as full, even though its
/// block bitmap correctly marks the tail as unavailable. Fix both primary
/// counters before mounting. Never run this on a capture or on ext4.
fn check_fresh_ext2(path: &Path) -> Result<(), UserDataError> {
    use std::io::{Read, Seek, SeekFrom::Start, Write};

    const BLOCK: u64 = 4096;
    const SUPER: u64 = 1024;
    const DESC: u64 = 32;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let mut sb = [0; 256];
    file.seek(Start(SUPER))?;
    file.read_exact(&mut sb)?;
    let field = |i| u32::from_le_bytes(sb[i..i + 4].try_into().unwrap());
    let blocks = field(4);
    let per_group = field(32);
    // Only the plain ext2 layout emitted by MkfsOptions::ext2().
    if sb[56..58] != [0x53, 0xef]
        || field(24) != 2
        || field(20) != 0
        || per_group != 32768
        || sb[254..256] != [32, 0]
        || blocks == 0
        || u64::from(blocks) * BLOCK > file.metadata()?.len()
    {
        return Err(UserDataError::Ext2Layout);
    }
    let tail = blocks % per_group;
    if tail == 0 {
        return Ok(());
    }
    let offset = BLOCK + u64::from(blocks / per_group) * DESC;
    let mut group = [0; DESC as usize];
    file.seek(Start(offset))?;
    file.read_exact(&mut group)?;
    let bitmap_block = u32::from_le_bytes(group[..4].try_into().unwrap());
    if !(blocks - tail..blocks).contains(&bitmap_block) {
        return Err(UserDataError::Ext2Layout);
    }
    let mut bitmap = [0; BLOCK as usize];
    file.seek(Start(u64::from(bitmap_block) * BLOCK))?;
    file.read_exact(&mut bitmap)?;
    let free: u32 = bitmap.iter().map(|b| b.count_zeros()).sum();
    if free > tail {
        return Err(UserDataError::Ext2Layout);
    }
    let reported = u32::from(u16::from_le_bytes(group[12..14].try_into().unwrap()));
    if reported == free {
        return Ok(());
    }
    let excess = per_group - tail;
    if reported != free + excess || field(12) < excess {
        return Err(UserDataError::Ext2Layout);
    }
    file.seek(Start(offset + 12))?;
    file.write_all(&(free as u16).to_le_bytes())?;
    file.seek(Start(SUPER + 12))?;
    file.write_all(&(field(12) - excess).to_le_bytes())?;
    Ok(())
}

/// Patch a private copy of the live image, or create a clean filesystem
/// when explicitly requested. Return the exact, verified partition bytes.
pub fn build_image(
    base: Option<&Path>,
    out: &Path,
    part_size: u64,
    overlay: &Overlay,
    progress: ProgressFn,
) -> Result<Vec<u8>, UserDataError> {
    if part_size == 0 || !part_size.is_multiple_of(crate::gpt::LBA_SIZE as u64) {
        return Err(UserDataError::Size);
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(base) = base {
        if let (Ok(a), Ok(b)) = (std::fs::canonicalize(base), std::fs::canonicalize(out))
            && a == b
        {
            return Err(UserDataError::NotExt(
                "пути дампа и результата совпадают — дамп не модифицируется".into(),
            ));
        }
        progress(Progress::Step("userdata: копирую исходный образ".into()));
        if std::fs::copy(base, out)? != part_size {
            return Err(UserDataError::Size);
        }
    } else {
        progress(Progress::Step(format!(
            "userdata: собираю с нуля (чистый ext2, {} байт)",
            part_size
        )));
        let device = FileBlockDevice::create(out, part_size)?;
        // Prestigio's S21mountall.sh treats an unlabelled volume as needing
        // a resize and may format it on failure. We already use the full GPT size.
        ext4_lwext4::mkfs(device, &MkfsOptions::ext2().with_label("userdata"))?;
        check_fresh_ext2(out)?;
    }
    let device = FileBlockDevice::open(out)?;
    let fs = Ext4Fs::mount(device, false).map_err(|e| UserDataError::NotExt(e.to_string()))?;
    for dir in LAYOUT_DIRS {
        mkdir_all(&fs, Path::new(dir))?;
    }
    let wifi = match &overlay.wifi {
        Some(network) => Some(network.file(&saved_wifi(&fs)?)?),
        None => None,
    };
    let removed = obsolete_overrides(&overlay.files, |path, limit| -> Result<_, UserDataError> {
        let meta = match fs.metadata(path) {
            Ok(meta) if meta.is_file() && meta.size <= limit => meta,
            Ok(_) | Err(ext4_lwext4::Error::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut data = vec![0; meta.size as usize];
        std::io::Read::read_exact(&mut fs.open(path, OpenFlags::READ)?, &mut data)?;
        Ok(Some(data))
    })?;
    for path in &removed {
        fs.remove(path)?;
    }
    let files = overlay.files.iter().chain(&wifi);
    for f in files.clone() {
        write_file(&fs, f).map_err(|e| no_space(e, &f.path))?;
        progress(Progress::Step(format!(
            "userdata: добавляю {} ({} байт)",
            f.path,
            f.data.len()
        )));
    }
    fs.sync()?;
    fs.umount()?;

    // The path can disappear or change during a subsequent update. Verify
    // a copy of the exact bytes that the caller will retain for writing.
    let image = std::fs::read(out)?;
    if image.is_empty() || image.len() as u64 != part_size {
        return Err(UserDataError::Size);
    }
    verify(&image, files, &removed)?;
    progress(Progress::Step("userdata: проверка пройдена".into()));
    Ok(image)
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
    image: &[u8],
    files: impl Iterator<Item = &'a OverlayFile>,
    removed: &[&str],
) -> Result<(), UserDataError> {
    let device = MemoryBlockDevice::from_vec(image.to_vec(), crate::gpt::LBA_SIZE as u32);
    let fs = Ext4Fs::mount(device, true).map_err(|e| UserDataError::NotExt(e.to_string()))?;
    for &path in removed {
        if !matches!(fs.metadata(path), Err(ext4_lwext4::Error::NotFound(_))) {
            return Err(UserDataError::Verify { path: path.into() });
        }
    }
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
    fs.umount()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jb_core::model::Model;
    use jb_core::overlay::WifiNetwork;
    use jb_core::scenario::Params;
    use std::sync::Mutex;

    // Parallel mounts conflict inside lwext4.
    static LWEXT4_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn prestigio_uses_a_labelled_ext2_and_only_the_requested_init_overrides() {
        let _guard = LWEXT4_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("userdata.img");
        let size = 4 * 1024 * 1024 + 7 * 512;
        for (adbd, disable_voice_agent, wifi) in [
            (true, false, false),
            (true, true, true),
            (false, true, true),
            (false, false, false),
        ] {
            let params = Params {
                adbd,
                disable_voice_agent,
                wifi: wifi.then(|| WifiNetwork::new("IEEE", "password").unwrap()),
                no_backup: true,
                format_userdata: true,
            };
            let overlay = Overlay::new(Model::PrestigioSmartvoice, "test".into(), &params);
            let image = build_image(None, &out, size, &overlay, &|_| {}).unwrap();
            assert_eq!(image.len() as u64, size);
            let fs = Ext4Fs::mount(MemoryBlockDevice::from_vec(image, 512), true).unwrap();
            let stats = fs.stat().unwrap();
            assert_eq!(stats.volume_name, "userdata");
            assert!(stats.free_blocks < stats.total_blocks);
            assert!(fs.is_dir("/overlay/work"));
            assert!(fs.is_file("/overlay/upper/etc/jailbreak"));
            assert!(!fs.exists("/overlay/upper/etc/init.d/.usb_config"));
            for (file, expected) in [
                ("usr/bin/adbd", adbd),
                ("etc/init.d/S25fwlabel.sh", adbd),
                ("etc/init.d/S97voice-agent.sh", disable_voice_agent),
                ("etc/init.d/S98selfcheck.sh", disable_voice_agent),
            ] {
                let path = format!("/overlay/upper/{file}");
                assert_eq!(fs.is_file(&path), expected, "{file}");
                if expected {
                    assert_eq!(fs.metadata(&path).unwrap().mode & 0o777, 0o755);
                }
            }
            assert_eq!(fs.is_file(WIFI_CONFIG), wifi);
            if wifi {
                assert_eq!(fs.metadata(WIFI_CONFIG).unwrap().mode & 0o777, 0o600);
                let config = String::from_utf8(saved_wifi(&fs).unwrap()).unwrap();
                assert!(config.contains("ssid=49454545\n"));
                assert!(!config.contains("password"));
            }
            fs.umount().unwrap();
        }
    }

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
            let bytes = build_image(None, &image, 4 * 1024 * 1024, overlay, &|_| {}).unwrap();
            std::fs::remove_file(&image).unwrap();
            read_marker(bytes)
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
        let mut files = Overlay::new(Model::Capsula, "original".into(), &Default::default());
        files.wifi = Some(WifiNetwork::new("old", "password").unwrap());
        build_image(None, &base, size, &files, &|_| {}).unwrap();
        assert_eq!(base.metadata().unwrap().len(), size);
        let before = jb_core::backup_store::file_sha256(&base).unwrap();

        // Replacing an existing file must also truncate the old contents.
        let mut updated = Overlay::new(Model::Capsula, "new".into(), &Default::default());
        updated.wifi = Some(WifiNetwork::new("new", "password").unwrap());
        build_image(Some(&base), &out, size, &updated, &|_| {}).unwrap();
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
    fn reinstall_removes_adbd_and_self_check_override_but_keeps_a_modified_voice_script() {
        let _guard = LWEXT4_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.img");
        let out = dir.path().join("out.img");
        let size = 4 * 1024 * 1024;
        let next = Params {
            adbd: false,
            ..Params::default()
        };
        let marker = "capsula-jb userspace 2026-01-03T00:00:00Z version=1.2.3\n";
        let mut original = Overlay::new(
            Model::Capsula,
            marker.into(),
            &Params {
                disable_voice_agent: true,
                ..Params::default()
            },
        );
        let script = "/overlay/upper/etc/init.d/S97voice-agent.sh";
        let custom = b"#!/bin/sh\nexit 1\n"; // same length as the stub
        original
            .files
            .iter_mut()
            .find(|f| f.path == script)
            .unwrap()
            .data = custom.to_vec();
        build_image(None, &base, size, &original, &|_| {}).unwrap();
        let updated = Overlay::new(Model::Capsula, marker.into(), &next);
        build_image(Some(&base), &out, size, &updated, &|_| {}).unwrap();
        let fs = Ext4Fs::mount(FileBlockDevice::open_read_only(&out).unwrap(), true).unwrap();
        assert!(!fs.exists("/overlay/upper/usr/bin/adbd"));
        assert!(!fs.exists("/overlay/upper/etc/init.d/S98selfcheck.sh"));
        let mut bytes = Vec::new();
        fs.open(script, OpenFlags::READ)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, custom);
    }

    #[test]
    fn garbage_dump_is_rejected_without_formatting_it() {
        let _guard = LWEXT4_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("dump.img");
        std::fs::write(&dump, vec![0xffu8; 1024 * 1024]).unwrap();
        let out = dir.path().join("out.img");
        let err =
            build_image(Some(&dump), &out, 1024 * 1024, &Overlay::default(), &|_| {}).unwrap_err();
        assert!(matches!(err, UserDataError::NotExt(_)), "{err}");
    }
}
