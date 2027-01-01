//! The A113X data-partition image builder. On the Mini the data
//! partition is UBI with one UBIFS volume (the overlayfs upper layer
//! source), so the overlay is applied by repacking the filesystem with
//! the `ubifs` crate: open the capture (journal replay included),
//! extract the tree, inject the overlay files, mkfs the tree back with
//! the stock parameters and wrap it into a UBI image again.
//!
//! The rebuilt image is EXACTLY the partition size (the logical
//! capacity `store size` reports at write time): the UBI part carries
//! the filesystem, the tail is free PEBs (an EC header + 0xFF — the
//! state ubiformat leaves). The volume is created with the autoresize
//! flag, so the kernel expands the filesystem over the free PEBs at
//! first attach — the standard `mkfs.ubifs -c` + `ubimkvol -m` flow;
//! UBIFS grows up to max_leb_cnt before validating the journal size.

use anyhow::{Context, Result, anyhow, ensure};
use jb_core::overlay::{
    LAYOUT_DIRS, MARKER_PATH, MAX_MARKER_SIZE, MAX_WIFI_CONFIG, Overlay, OverlayFile, WIFI_CONFIG,
    WifiConfigError, WifiNetwork, obsolete_overrides,
};
use jb_core::progress::{Progress, ProgressFn};
use std::io::Write;
use std::path::Path;
use ubifs::Compr;
use ubifs::Plan;
use ubifs::media::Superblock;
use ubifs::mkfs;
use ubifs::reader::Ubifs;
use ubifs::tree::{Inode, Kind};
use ubifs::ubi::{Dump, EcHeader, UBI_EC_HDR_SIZE, UBI_VID_DYNAMIC, UbiGeometry};
use ubifs::ubinize;

/// NAND geometry of the Mini: a PEB is 64 pages of 2 KiB (+64 B OOB).
const PEB_SIZE: u32 = amlogic::bbt::PEB_SIZE;
const MIN_IO_SIZE: u32 = amlogic::nand::PAGE_SIZE;
/// The LEB-count ceiling of the stock data volume (its mkfs `-c`): the
/// kernel sizes the LPT from it and grows the filesystem up to it.
const MAX_LEB_CNT: u32 = 2212;
/// The stock volume name (the kernel mounts by id; the name is kept
/// for the tools).
const VOLUME_NAME: &str = "data";

#[derive(Debug, thiserror::Error)]
pub enum DataImageError {
    /// The capture did not parse as UBI/UBIFS — raw or unknown format.
    #[error(
        "захват data не читается как UBI/UBIFS: {0}.\n  проверьте границы и целостность дампа. --format-userdata удалит содержимое"
    )]
    NotUbifs(String),
    #[error("UBI-образ раздела ({0} байт) не влезает в ёмкость {1}")]
    TooBig(u64, u64),
    #[error(transparent)]
    Ubifs(#[from] ubifs::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Build the data partition image: EXACTLY `capacity` bytes, patching
/// the `base` capture when given, from scratch otherwise. The result
/// is verified by re-reading it before the writer picks it up.
pub fn build_image(
    base: Option<&Path>,
    out: &Path,
    capacity: u64,
    files: &[OverlayFile],
    progress: ProgressFn,
) -> Result<()> {
    build(base, out, capacity, files, None, progress, false).map(|_| ())
}

/// Bind the subsequent NAND write to the exact bytes that passed validation.
pub(crate) fn build_verified(
    base: Option<&Path>,
    out: &Path,
    capacity: u64,
    overlay: &Overlay,
    progress: ProgressFn,
) -> Result<Vec<u8>> {
    build(
        base,
        out,
        capacity,
        &overlay.files,
        overlay.wifi.as_ref(),
        progress,
        false,
    )
}

/// Explicit offline salvage for diagnostics. Never invoked by the device
/// workflow: a scan can discard files or resurrect obsolete writes.
pub fn salvage_image(
    base: &Path,
    out: &Path,
    capacity: u64,
    files: &[OverlayFile],
    progress: ProgressFn,
) -> Result<()> {
    build(Some(base), out, capacity, files, None, progress, true).map(|_| ())
}

fn build(
    base: Option<&Path>,
    out: &Path,
    capacity: u64,
    files: &[OverlayFile],
    wifi: Option<&WifiNetwork>,
    progress: ProgressFn,
    salvage: bool,
) -> Result<Vec<u8>> {
    ensure!(
        capacity > 0 && capacity.is_multiple_of(PEB_SIZE as u64),
        "ёмкость раздела не кратна PEB ({capacity} байт)"
    );
    ensure!(
        capacity <= u64::from(amlogic::nand::NAND_SIZE),
        "ёмкость раздела больше NAND ({capacity} байт)"
    );
    if let Some(dump) = base
        && let (Ok(a), Ok(b)) = (std::fs::canonicalize(dump), std::fs::canonicalize(out))
    {
        ensure!(
            a != b,
            "пути захвата и результата совпадают — захват не модифицируется"
        );
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut ubi_opts = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE);
    let (geom, leb_size) = ubi_opts.geometry().context("геометрия UBI платформы")?;

    // The filesystem: patched out of the capture (its own superblock is
    // the source of the parameters), or built fresh from the profile.
    // The tree is a walk::Plan so that hard links in the capture
    // survive the repack.
    let mut saved_wifi = Vec::new();
    let (mut plan, opts, ec, image_seq) = match base {
        Some(dump) => {
            progress(Progress::Step("data: читаю исходный образ".into()));
            ensure!(
                std::fs::metadata(dump)?.len() <= u64::from(amlogic::nand::NAND_SIZE),
                "захват раздела больше NAND"
            );
            let raw = std::fs::read(dump).context("чтение исходного образа data")?;
            let dump = parse_data_dump(&raw)?;
            let lebs = dump.volume_lebs(0);
            let opts = capture_options(&read_superblock(&lebs)?, leb_size)?;
            let plan = if salvage {
                let (plan, report) = ubifs::fsck::rebuild(&lebs)?;
                progress(Progress::Step(format!(
                    "data: восстановление fsck с возможными потерями, {report:?}"
                )));
                plan
            } else {
                let fs = Ubifs::new_with_volume_size(lebs, dump.vtbl[0].reserved_pebs)
                    .context("не удалось открыть data и воспроизвести журнал UBIFS")?;
                fs.verify().context("проверка исходного дерева UBIFS")?;
                if wifi.is_some()
                    && let Some(inum) = fs.lookup(WIFI_CONFIG)?
                {
                    let ino = fs.ino_node(inum)?.ok_or(WifiConfigError::Invalid)?;
                    ensure!(
                        ino.mode & 0o170000 == 0o100000 && ino.size <= MAX_WIFI_CONFIG,
                        WifiConfigError::Invalid
                    );
                    saved_wifi = fs.read_file(inum, ino.size)?;
                }
                let mut plan = fs.extract_plan()?;
                let removed = obsolete_overrides(files, |path, limit| -> Result<_> {
                    let Some(inum) = fs.lookup(path)? else {
                        return Ok(None);
                    };
                    let ino = fs.ino_node(inum)?.context("нет inode в исходном образе")?;
                    if ino.mode & 0o170000 != 0o100000 || ino.size > limit {
                        return Ok(None);
                    }
                    Ok(Some(fs.read_file(inum, ino.size)?))
                })?;
                for path in removed {
                    let components: Vec<_> = path.split('/').skip(1).map(String::from).collect();
                    plan.unlink(&components)?;
                }
                plan
            };
            ensure!(
                dump.max_ec() < i32::MAX as u64,
                "исчерпан счётчик стираний UBI"
            );
            (
                plan,
                opts,
                dump.max_ec() + 1,
                dump.image_seq().unwrap_or_default(),
            )
        }
        None => {
            progress(Progress::Step(format!(
                "data: чистый ubifs на {capacity} байт"
            )));
            let mut opts = mkfs::Options::new(MIN_IO_SIZE, leb_size, MAX_LEB_CNT);
            // the layout parameters of the stock data volume
            opts.log_lebs = Some(5);
            opts.orph_lebs = 1;
            opts.default_compr = Compr::Lzo;
            (ubifs::walk::Plan::from_tree(fresh_tree()?), opts, 1, 0)
        }
    };
    clear_overlay_work(&mut plan)?;
    let config = wifi.map(|network| network.file(&saved_wifi)).transpose()?;
    let files = files.iter().chain(&config);
    for f in files.clone() {
        inject(&mut plan, f, progress)?;
    }
    let image = mkfs::mkfs_plan(&plan, &opts).context("сборка UBIFS")?;
    // Reserve the mount-time minimum even if autoresize has no spare PEBs.
    let reserved = u64::from(image.geometry.minimum_volume_lebs()?);
    // Two layout PEBs and one each for wear leveling and atomic changes.
    let needed = (reserved + 4) * u64::from(PEB_SIZE);
    ensure!(needed <= capacity, DataImageError::TooBig(needed, capacity));
    ubi_opts.ec = ec;
    ubi_opts.image_seq = image_seq;

    // One dynamic autoresize volume, the stock name: at attach the
    // kernel grows it over every free PEB of the partition.
    let volume = ubinize::Volume {
        vol_type: ubinize::VolType::Dynamic,
        vol_id: 0,
        vol_name: VOLUME_NAME.to_string(),
        vol_alignment: 1,
        vol_flags: Some(ubinize::VolFlags::Autoresize),
        image: Some(image.to_vec()),
        bytes: reserved * u64::from(leb_size),
    };
    let ubi = ubinize::build_image(&ubi_opts, &[volume])?;
    ensure!(
        ubi.len() as u64 <= capacity,
        DataImageError::TooBig(ubi.len() as u64, capacity)
    );

    // The tail: free PEBs (an EC header + 0xFF), continuing the capture's
    // counters. The image is exactly the partition size.
    let header = EcHeader {
        ec,
        vid_hdr_offset: geom.vid_hdr_offset,
        data_offset: geom.data_offset,
        image_seq,
    }
    .to_bytes();
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(&ubi)?;
    let mut empty = vec![0xff; PEB_SIZE as usize];
    empty[..UBI_EC_HDR_SIZE].copy_from_slice(&header);
    for _ in 0..(capacity - ubi.len() as u64) / u64::from(PEB_SIZE) {
        pending.write_all(&empty)?;
    }
    pending.as_file().sync_all()?;
    let raw = std::fs::read(pending.path())?;
    ensure!(raw.len() as u64 == capacity, "неполный образ data");
    let peb = PEB_SIZE as usize;
    let data = geom.data_offset as usize;
    ensure!(
        raw.starts_with(&ubi)
            && raw[ubi.len()..].chunks_exact(peb).all(|p| p == empty)
            && raw[data..peb] == raw[peb + data..2 * peb],
        "данные, копии таблицы томов или свободные блоки UBI не совпадают"
    );
    let dump = parse_data_dump(&raw)?;
    ensure!(
        dump.image_seq() == Some(image_seq)
            && dump.max_ec() == ec
            && u64::from(dump.vtbl[0].reserved_pebs) == reserved
            && dump.vtbl[0].flags & ubifs::ubi::UBI_VTBL_AUTORESIZE_FLG != 0,
        "неверные параметры собранного тома UBI"
    );
    let fs = Ubifs::new_with_volume_size(dump.volume_lebs(0), dump.vtbl[0].reserved_pebs)?;
    fs.verify()?;
    let after = fs.extract_plan()?;
    normalize_mkfs_metadata(&mut plan.root, opts.default_compr != Compr::None);
    ensure!(
        plan.root == after.root,
        "дерево data изменилось при пересборке"
    );
    for f in files {
        let inum = fs
            .lookup(&f.path)?
            .with_context(|| format!("{} не найден в образе", f.path))?;
        let ino = fs.ino_node(inum)?.context("нет inode в собранном образе")?;
        ensure!(
            ino.mode == 0o100000 | (f.mode & 0o7777)
                && ino.size == f.data.len() as u64
                && fs.read_file(inum, ino.size)? == f.data,
            "{} не совпал после сборки",
            f.path
        );
    }
    pending.persist(out).map_err(|e| e.error)?;
    progress(Progress::Step("data: проверка пройдена".into()));
    Ok(raw)
}

/// Use the current UBIFS index and journal, including deletions since the
/// last commit. Never scan raw NAND for marker strings.
pub(crate) fn read_marker(raw: &[u8]) -> Result<Option<Vec<u8>>> {
    let dump = parse_data_dump(raw)?;
    let fs = Ubifs::new_with_volume_size(dump.volume_lebs(0), dump.vtbl[0].reserved_pebs)?;
    let Some(inum) = fs.lookup(MARKER_PATH)? else {
        return Ok(None);
    };
    let inode = fs.ino_node(inum)?.context("нет inode маркера")?;
    ensure!(
        inode.mode & 0o170000 == 0o100000 && inode.size <= MAX_MARKER_SIZE,
        "некорректный маркер"
    );
    Ok(Some(fs.read_file(inum, inode.size)?))
}

/// Check the UBI layout of a complete data partition before mapping its LEBs.
pub fn parse_data_dump(raw: &[u8]) -> Result<Dump<'_>> {
    let geom = UbiGeometry::from_peb_size(PEB_SIZE, MIN_IO_SIZE);
    let dump = Dump::parse(raw, geom).map_err(|e| DataImageError::NotUbifs(e.to_string()))?;
    ensure!(
        dump.volumes() == [(0, VOLUME_NAME.to_owned(), UBI_VID_DYNAMIC)]
            && dump.vtbl[0].upd_marker == 0
            && dump.vtbl[0].alignment == 1,
        "ожидался один динамический том data без незавершённого обновления"
    );
    // The application receives a partition, including the free blocks.
    // A compact ubinize image may omit those blocks and is not a capture.
    ensure!(
        dump.vtbl[0].reserved_pebs as usize <= raw.len() / geom.peb_size as usize - 2,
        "размер тома data превышает доступное место в захвате"
    );
    Ok(dump)
}

fn read_superblock(lebs: &[Option<Vec<u8>>]) -> Result<Superblock> {
    let leb = lebs
        .first()
        .and_then(Option::as_deref)
        .context("нет суперблока UBIFS")?;
    let (node, ch) = ubifs::media::parse_node(leb, leb.len(), "superblock")?;
    ensure!(
        ch.node_type == ubifs::media::UBIFS_SB_NODE,
        "неверный суперблок UBIFS"
    );
    Ok(Superblock::parse(node)?)
}

fn capture_options(sb: &Superblock, leb_size: u32) -> Result<mkfs::Options> {
    ensure!(
        sb.min_io_size == MIN_IO_SIZE && sb.leb_size == leb_size,
        "геометрия захвата (min_io {}, LEB {}) не совпадает с платформой (min_io {MIN_IO_SIZE}, LEB {leb_size})",
        sb.min_io_size,
        sb.leb_size
    );
    ensure!(
        sb.fmt_version == 4
            && sb.ro_compat_version == 0
            && sb.key_fmt == 0
            && sb.flags & !(ubifs::media::UBIFS_FLG_BIGLPT | ubifs::media::UBIFS_FLG_SPACE_FIXUP)
                == 0,
        "формат захвата UBIFS не поддерживается ядром 4.9"
    );
    let mut opts = mkfs::Options::new(sb.min_io_size, sb.leb_size, sb.max_leb_cnt);
    opts.log_lebs = Some(sb.log_lebs);
    opts.orph_lebs = sb.orph_lebs;
    opts.fanout = sb.fanout;
    opts.lsave_cnt = sb.lsave_cnt;
    opts.max_bud_bytes = Some(sb.max_bud_bytes);
    opts.default_compr = compr(sb.default_compr)?;
    opts.uuid = sb.uuid;
    opts.keyhash = ubifs::KeyHash::from_u8(sb.key_hash)?;
    opts.time_gran = sb.time_gran;
    opts.space_fixup = sb.flags & ubifs::media::UBIFS_FLG_SPACE_FIXUP != 0;
    Ok(opts)
}

// The writer visits siblings in plan order, recomputes directory link
// counts and enables compression by default. Compare every other field,
// including timestamps, xattrs, symlink bytes and hard link targets.
fn normalize_mkfs_metadata(node: &mut Inode, compress: bool) {
    if matches!(node.kind, Kind::Hardlink { .. }) {
        return;
    }
    if compress {
        node.flags |= ubifs::media::UBIFS_COMPR_FL;
    }
    if let Kind::Dir(entries) = &mut node.kind {
        node.nlink = 2;
        for (_, child) in entries {
            node.nlink += u32::from(matches!(child.kind, Kind::Dir(_)));
            normalize_mkfs_metadata(child, compress);
        }
    }
}

/// The UBIFS compression algorithm by its on-flash code.
fn compr(code: u16) -> Result<Compr> {
    match code {
        0 => Ok(Compr::None),
        1 => Ok(Compr::Lzo),
        2 => Ok(Compr::Zlib),
        other => Err(anyhow!("компрессия {other} в захвате не поддерживается")),
    }
}

/// An empty root for a fresh filesystem: the directories the stock boot
/// scripts expect (the overlayfs workdir must EXIST and be empty).
fn fresh_tree() -> Result<Inode> {
    let mut root = Inode::dir(0o755, vec![]);
    for dir in LAYOUT_DIRS {
        let comps: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
        dir_at(&mut root, &comps)?;
    }
    Ok(root)
}

/// Walk (creating, mode 0755, as the ext4 builder does) to the directory
/// at `comps` below `node`.
fn dir_at<'a>(node: &'a mut Inode, comps: &[&str]) -> Result<&'a mut Vec<(String, Inode)>> {
    let mut node = node;
    for name in comps {
        let Kind::Dir(children) = &mut node.kind else {
            return Err(anyhow!("путь overlay: родитель {name} — не каталог"));
        };
        let idx = match children.iter().position(|(n, _)| n == name) {
            Some(i) => i,
            None => {
                children.push((name.to_string(), Inode::dir(0o755, vec![])));
                children.len() - 1
            }
        };
        node = &mut children[idx].1;
    }
    match &mut node.kind {
        Kind::Dir(children) => Ok(children),
        _ => Err(anyhow!("родитель overlay-файла не каталог")),
    }
}

/// The overlayfs scratch directory must be empty at mount. Unlink
/// individual leaves through Plan so owners outside the subtree retain
/// their data, attributes and the correct number of hardlinks.
fn clear_overlay_work(plan: &mut Plan) -> Result<()> {
    fn leaves(entries: &[(String, Inode)], path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        for (name, node) in entries {
            path.push(name.clone());
            match &node.kind {
                Kind::Dir(sub) => leaves(sub, path, out),
                _ => out.push(path.clone()),
            }
            path.pop();
        }
    }
    let dir = ["overlay", "work"];
    let mut paths = Vec::new();
    leaves(
        dir_at(&mut plan.root, &dir)?,
        &mut dir.map(String::from).to_vec(),
        &mut paths,
    );
    for path in paths {
        plan.unlink(&path)?;
    }
    dir_at(&mut plan.root, &dir)?.clear();
    Ok(())
}

/// Insert or replace one overlay file in the tree: create the missing
/// parents, rewrite the content, keep the mode (the owner is root —
/// the same as the ext4 builder's set_owner(0, 0)).
fn inject(plan: &mut Plan, f: &OverlayFile, progress: ProgressFn) -> Result<()> {
    let comps: Vec<&str> = f.path.split('/').filter(|s| !s.is_empty()).collect();
    let (name, dirs) = comps.split_last().context("пустой путь overlay-файла")?;
    ensure!(
        !comps.iter().any(|c| matches!(*c, "." | "..")) && !comps.starts_with(&["overlay", "work"]),
        "неверный путь overlay-файла"
    );
    let mut children = dir_at(&mut plan.root, dirs)?;
    if children.iter().any(|(n, _)| n == name) {
        let path: Vec<_> = comps.iter().map(|s| s.to_string()).collect();
        plan.unlink(&path)
            .with_context(|| format!("замена {}", f.path))?;
        children = dir_at(&mut plan.root, dirs)?;
    }
    let file = Inode::file(f.mode & 0o7777, f.data.clone());
    children.push((name.to_string(), file));
    progress(Progress::Step(format!(
        "data: {} ({} байт, права {:o})",
        f.path,
        f.data.len(),
        f.mode
    )));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Enough for the stock journal plus UBI reserves.
    const CAPACITY: u64 = 128 * PEB_SIZE as u64;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jb-data-image-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn files() -> Vec<OverlayFile> {
        vec![
            OverlayFile {
                path: "/overlay/upper/usr/bin/adbd".into(),
                data: (0..50_000u32).map(|i| (i % 251) as u8).collect(),
                mode: 0o755,
            },
            OverlayFile {
                path: "/overlay/upper/etc/init.d/.usb_config".into(),
                data: b"usb_adb_en\n".to_vec(),
                mode: 0o644,
            },
            OverlayFile {
                path: "/overlay/upper/etc/jailbreak".into(),
                data: b"test-marker\n".to_vec(),
                mode: 0o644,
            },
        ]
    }

    fn quiet(_ev: Progress) {}

    /// A stock-like capture: one data volume with a small tree (the
    /// overlay dirs already in place), built with the platform
    /// geometry, padded to the test capacity.
    fn synthetic_base(dir: &Path) -> PathBuf {
        let root = Inode::dir(
            0o755,
            vec![
                (
                    "voice-agent".into(),
                    Inode::dir(
                        0o755,
                        vec![(
                            "session.json".into(),
                            Inode::file(0o600, b"{\"state\": 1}".to_vec()),
                        )],
                    ),
                ),
                (
                    "overlay".into(),
                    Inode::dir(
                        0o755,
                        vec![
                            ("upper".into(), Inode::dir(0o755, vec![])),
                            ("work".into(), Inode::dir(0o755, vec![])),
                        ],
                    ),
                ),
            ],
        );
        write_base(dir, &Plan::from_tree(root))
    }

    fn write_base(dir: &Path, plan: &Plan) -> PathBuf {
        let (geom, leb_size) = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE)
            .geometry()
            .unwrap();
        let mut opts = mkfs::Options::new(MIN_IO_SIZE, leb_size, 64);
        opts.default_compr = Compr::Lzo;
        opts.log_lebs = Some(5);
        opts.orph_lebs = 1;
        let image = mkfs::mkfs_plan(plan, &opts).unwrap();
        let volume = ubinize::Volume {
            vol_type: ubinize::VolType::Dynamic,
            vol_id: 0,
            vol_name: VOLUME_NAME.into(),
            vol_alignment: 1,
            vol_flags: None,
            image: Some(image.to_vec()),
            bytes: image.geometry.leb_cnt as u64 * leb_size as u64,
        };
        let mut raw =
            ubinize::build_image(&ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE), &[volume]).unwrap();
        let header = EcHeader {
            ec: 1,
            vid_hdr_offset: geom.vid_hdr_offset,
            data_offset: geom.data_offset,
            image_seq: 0,
        }
        .to_bytes();
        while (raw.len() as u64) < CAPACITY {
            raw.extend_from_slice(&header);
            raw.extend(std::iter::repeat_n(
                0xFF,
                (PEB_SIZE as usize) - UBI_EC_HDR_SIZE,
            ));
        }
        let path = dir.join("capture-data.bin");
        std::fs::write(&path, &raw).unwrap();
        path
    }

    /// Open a built image read-only: (fs, ) for content assertions.
    fn open_image(path: &Path) -> Ubifs {
        let raw = std::fs::read(path).unwrap();
        let geom = UbiGeometry::from_peb_size(PEB_SIZE, MIN_IO_SIZE);
        let dump = Dump::parse(&raw, geom).unwrap();
        Ubifs::new(dump.volume_lebs(0)).unwrap()
    }

    fn assert_overlay(fs: &Ubifs) {
        for f in files() {
            let inum = fs.lookup(&f.path).unwrap().expect("overlay file present");
            let content = fs.read_file(inum, f.data.len() as u64).unwrap();
            assert_eq!(content, f.data, "{}", f.path);
            let ino = fs.ino_node(inum).unwrap().unwrap();
            assert_eq!(ino.mode & 0o7777, f.mode, "{}", f.path);
        }
    }

    fn assert_layout_dirs(fs: &Ubifs) {
        for dir in LAYOUT_DIRS {
            let inum = fs.lookup(dir).unwrap().expect("layout dir present");
            let ino = fs.ino_node(inum).unwrap().unwrap();
            assert_eq!(ino.mode & 0o170000, 0o040000, "{dir} is a directory");
        }
    }

    #[test]
    fn reinstall_restores_voice_and_self_check_and_keeps_a_modified_adbd() {
        use jb_core::model::Model;
        use jb_core::scenario::Params;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.img");
        let out = dir.path().join("out.img");
        let next = Params {
            adbd: false,
            ..Params::default()
        };
        let old = Params {
            disable_voice_agent: true,
            ..next.clone()
        };
        let marker = "capsula-jb userspace 2026-01-03T00:00:00Z\n";
        let mut original = Overlay::new(Model::CapsulaMiniAmlogic, marker.into(), &old);
        let adbd = "/overlay/upper/usr/bin/adbd";
        original.files.push(OverlayFile {
            path: adbd.into(),
            data: b"custom".to_vec(),
            mode: 0o755,
        });
        build_verified(None, &base, CAPACITY, &original, &quiet).unwrap();
        let updated = Overlay::new(Model::CapsulaMiniAmlogic, marker.into(), &next);
        build_verified(Some(&base), &out, CAPACITY, &updated, &quiet).unwrap();
        let fs = open_image(&out);
        for script in ["S97voice-agent.sh", "S98selfcheck.sh"] {
            let path = format!("/overlay/upper/etc/init.d/{script}");
            assert_eq!(fs.lookup(&path).unwrap(), None, "{path}");
        }
        let inum = fs.lookup(adbd).unwrap().unwrap();
        assert_eq!(fs.read_file(inum, 6).unwrap(), b"custom");
    }

    #[test]
    fn wifi_uses_the_captured_config_only_when_patching() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("base.img");
        let saved = OverlayFile {
            path: WIFI_CONFIG.into(),
            data: b"network={\nssid=\"old\"\npriority=41\n}\n".to_vec(),
            mode: 0o600,
        };
        build_image(None, &base, CAPACITY, &[saved], &quiet).unwrap();
        let overlay = Overlay {
            wifi: Some(WifiNetwork::new("new", "password").unwrap()),
            ..Overlay::default()
        };
        let out = d.path().join("out.img");
        for (input, priority) in [(Some(base.as_path()), 42), (None, 1)] {
            build_verified(input, &out, CAPACITY, &overlay, &quiet).unwrap();
            let fs = open_image(&out);
            let inum = fs.lookup(WIFI_CONFIG).unwrap().unwrap();
            let ino = fs.ino_node(inum).unwrap().unwrap();
            let text = String::from_utf8(fs.read_file(inum, ino.size).unwrap()).unwrap();
            assert_eq!(text.contains("ssid=\"old\""), input.is_some());
            assert!(text.contains("ssid=6e6577\n"));
            assert!(text.ends_with(&format!("priority={priority}\n}}\n")));
            assert_eq!(ino.mode & 0o777, 0o600);
        }
    }

    #[test]
    fn patch_keeps_stock_content_and_exact_size() {
        let d = tmpdir("patch");
        let base = synthetic_base(&d);
        assert_eq!(read_marker(&std::fs::read(&base).unwrap()).unwrap(), None);
        let out = d.join("userdata.img");
        build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
        assert_eq!(
            read_marker(&std::fs::read(&out).unwrap())
                .unwrap()
                .as_deref(),
            Some(b"test-marker\n".as_slice())
        );
        assert_eq!(std::fs::metadata(&out).unwrap().len(), CAPACITY);
        let fs = open_image(&out);
        fs.verify().unwrap();
        assert_overlay(&fs);
        // the stock tree survived the repack
        let stock = b"{\"state\": 1}".to_vec();
        let inum = fs.lookup("/voice-agent/session.json").unwrap().unwrap();
        assert_eq!(fs.read_file(inum, stock.len() as u64).unwrap(), stock);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn broken_index_requires_explicit_offline_salvage() {
        let d = tmpdir("fsck");
        let base = synthetic_base(&d);
        // blank the root index LEB: the strict open refuses, the
        // explicit offline fsck-rebuild recovers the tree from the scan
        let mut raw = std::fs::read(&base).unwrap();
        let lebs = Dump::parse(&raw, UbiGeometry::from_peb_size(PEB_SIZE, MIN_IO_SIZE))
            .unwrap()
            .volume_lebs(0);
        let l1 = lebs[1].as_ref().unwrap();
        let (node, _) = ubifs::media::parse_node(l1, l1.len(), "master").unwrap();
        let mst = ubifs::media::Master::parse(node).unwrap();
        let idx = lebs[mst.root_lnum as usize].as_ref().unwrap().clone();
        let at = raw
            .windows(idx.len())
            .position(|w| w == idx.as_slice())
            .expect("the index LEB is in the dump");
        raw[at..at + idx.len()].fill(0xFF);
        assert!(read_marker(&raw).is_err());
        let broken = d.join("capture-broken.bin");
        std::fs::write(&broken, &raw).unwrap();

        let out = d.join("userdata.img");
        assert!(build_image(Some(&broken), &out, CAPACITY, &files(), &quiet).is_err());
        assert!(!out.exists());
        salvage_image(&broken, &out, CAPACITY, &files(), &quiet).unwrap();
        assert_eq!(std::fs::metadata(&out).unwrap().len(), CAPACITY);
        let fs = open_image(&out);
        fs.verify().unwrap();
        assert_overlay(&fs);
        // the whole stock tree survived the salvage
        let stock = b"{\"state\": 1}".to_vec();
        let inum = fs.lookup("/voice-agent/session.json").unwrap().unwrap();
        assert_eq!(fs.read_file(inum, stock.len() as u64).unwrap(), stock);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn fresh_build_has_the_layout_dirs_and_exact_size() {
        let d = tmpdir("fresh");
        let out = d.join("userdata.img");
        build_image(None, &out, CAPACITY, &files(), &quiet).unwrap();
        assert_eq!(std::fs::metadata(&out).unwrap().len(), CAPACITY);
        let fs = open_image(&out);
        fs.verify().unwrap();
        assert_overlay(&fs);
        assert_layout_dirs(&fs);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn repacking_a_built_image_is_idempotent() {
        let d = tmpdir("repatch");
        let first = d.join("first.img");
        build_image(None, &first, CAPACITY, &files(), &quiet).unwrap();
        let second = d.join("second.img");
        build_image(Some(&first), &second, CAPACITY, &files(), &quiet).unwrap();
        assert_eq!(std::fs::metadata(&second).unwrap().len(), CAPACITY);
        assert_overlay(&open_image(&second));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn garbage_base_is_rejected_with_a_hint() {
        let d = tmpdir("garbage");
        let base = d.join("capture.bin");
        std::fs::write(&base, vec![0xffu8; 2 * PEB_SIZE as usize]).unwrap();
        let out = d.join("userdata.img");
        let err = build_image(Some(&base), &out, CAPACITY, &files(), &quiet)
            .expect_err("a garbage capture must be rejected");
        assert!(err.to_string().contains("--format-userdata"), "{err}");
        assert!(!out.exists(), "nothing is written on rejection");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn capacity_must_be_a_whole_number_of_pebs() {
        let d = tmpdir("capacity");
        let out = d.join("userdata.img");
        let err = build_image(None, &out, CAPACITY + 512, &files(), &quiet)
            .expect_err("a page-multiple-but-not-PEB capacity must be rejected");
        assert!(err.to_string().contains("PEB"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mismatch_between_commit_start_and_master_never_publishes_salvage() {
        let d = tempfile::tempdir().unwrap();
        let base = synthetic_base(d.path());
        let mut raw = std::fs::read(&base).unwrap();
        // Two layout PEBs precede the volume. Replace CS including its CRC.
        let at = (2 + ubifs::media::UBIFS_LOG_LNUM as usize) * PEB_SIZE as usize + 4096;
        let cs = ubifs::CsNode { cmt_no: 888 }.to_node(800);
        raw[at..at + cs.len()].copy_from_slice(&cs);
        std::fs::write(&base, &raw).unwrap();
        let out = d.path().join("old.img");
        std::fs::write(&out, b"previous").unwrap();
        let err = build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap_err();
        assert!(format!("{err:#}").contains("commit 888"));
        assert_eq!(std::fs::read(out).unwrap(), b"previous");
        assert_eq!(std::fs::read(base).unwrap(), raw);
    }

    #[test]
    fn image_sequence_and_erase_counter_cover_every_peb() {
        let d = tempfile::tempdir().unwrap();
        let base = synthetic_base(d.path());
        let mut raw = std::fs::read(&base).unwrap();
        let mut ec = EcHeader::parse(&raw).unwrap();
        ec.image_seq = 123456;
        ec.ec = 42;
        let last = raw.len() - PEB_SIZE as usize;
        raw[last..last + UBI_EC_HDR_SIZE].copy_from_slice(&ec.to_bytes());
        std::fs::write(&base, &raw).unwrap();
        let out = d.path().join("image");
        build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
        for p in std::fs::read(&out)
            .unwrap()
            .as_chunks::<{ PEB_SIZE as usize }>()
            .0
        {
            let h = EcHeader::parse(p).unwrap();
            assert_eq!((h.ec, h.image_seq), (43, 123456));
        }
        ec.image_seq = 987;
        raw[..UBI_EC_HDR_SIZE].copy_from_slice(&ec.to_bytes());
        std::fs::write(&base, raw).unwrap();
        let err = build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap_err();
        assert!(format!("{err:#}").contains("image_seq"));
    }

    #[test]
    fn repack_empties_only_work_preserving_links_outside() {
        for owner_in_work in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let (owner, alias) = if owner_in_work {
                (vec!["overlay", "work", "nested"], vec!["overlay", "upper"])
            } else {
                (vec!["overlay", "upper"], vec!["overlay", "work", "nested"])
            };
            let mut plan = Plan::from_tree(Inode::dir(0o755, vec![]));
            let mut file = Inode::file(0o640, b"original".to_vec());
            file.nlink = 2;
            let mut target: Vec<_> = owner.iter().map(|s| s.to_string()).collect();
            target.push("link".into());
            let marker = Inode::with_kind(
                file.mode,
                Kind::Hardlink {
                    target: target.clone(),
                },
            );
            dir_at(&mut plan.root, &owner)
                .unwrap()
                .push(("link".into(), file));
            dir_at(&mut plan.root, &alias)
                .unwrap()
                .push(("link".into(), marker));
            plan.link_groups.push(ubifs::walk::LinkGroup {
                tree_path: target,
                nlink: 2,
                order_key: 0,
            });
            let base = write_base(d.path(), &plan);
            let out = d.path().join("patched.img");
            build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
            let fs = open_image(&out);
            assert!(fs.lookup("/overlay/work").unwrap().is_some());
            assert!(fs.lookup("/overlay/work/nested").unwrap().is_none());
            let id = fs.lookup("/overlay/upper/link").unwrap().unwrap();
            assert_eq!(fs.ino_node(id).unwrap().unwrap().nlink, 1);
            assert_eq!(fs.read_file(id, 8).unwrap(), b"original");
        }
    }

    #[test]
    fn replacing_owner_or_alias_preserves_the_other_links_and_xattrs() {
        for replaced in ["a", "b"] {
            let mut file = Inode::file(0o640, b"stock".to_vec()).with_times_nsec(42, 125);
            file.uid = 99;
            file.gid = 4;
            file.nlink = 3;
            file.xattrs
                .push(("user.label".into(), b"preserve".to_vec()));
            let group = ubifs::walk::LinkGroup {
                tree_path: vec!["a".into()],
                nlink: 3,
                order_key: 0,
            };
            let marker = Inode::with_kind(
                file.mode,
                Kind::Hardlink {
                    target: group.tree_path.clone(),
                },
            );
            let plan = Plan {
                root: Inode::dir(
                    0o755,
                    vec![
                        ("a".into(), file),
                        ("b".into(), marker.clone()),
                        ("c".into(), marker),
                    ],
                ),
                link_groups: vec![group],
            };
            let d = tempfile::tempdir().unwrap();
            let base = write_base(d.path(), &plan);
            let out = d.path().join("out.img");
            let overlay = [OverlayFile {
                path: format!("/{replaced}"),
                data: b"new".to_vec(),
                mode: 0o600,
            }];
            build_image(Some(&base), &out, CAPACITY, &overlay, &quiet).unwrap();
            let fs = open_image(&out);
            let saved = fs.lookup("/c").unwrap().unwrap();
            let other = if replaced == "a" { "/b" } else { "/a" };
            assert_eq!(fs.lookup(other).unwrap(), Some(saved));
            let original = fs.ino_node(saved).unwrap().unwrap();
            assert_eq!(
                (
                    original.nlink,
                    original.uid,
                    original.gid,
                    original.mtime_nsec
                ),
                (2, 99, 4, 125)
            );
            assert_eq!(original.xattr_cnt, 1);
            assert_eq!(fs.read_file(saved, 5).unwrap(), b"stock");
            let updated = fs.lookup(&overlay[0].path).unwrap().unwrap();
            assert_ne!(saved, updated);
            assert_eq!(fs.ino_node(updated).unwrap().unwrap().nlink, 1);
        }
    }

    #[test]
    fn neither_a_directory_nor_a_non_directory_parent_can_be_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let base = synthetic_base(d.path());
        let out = d.path().join("image");
        for path in [
            "/voice-agent",
            "/voice-agent/session.json/oops",
            "/overlay/../oops",
        ] {
            let overlay = [OverlayFile {
                path: path.into(),
                data: vec![0],
                mode: 0o600,
            }];
            assert!(build_image(Some(&base), &out, CAPACITY, &overlay, &quiet).is_err());
            assert!(!out.exists());
        }
    }

    #[test]
    fn failed_self_check_does_not_replace_a_previous_image() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("image");
        std::fs::write(&out, b"previous").unwrap();
        let both = [
            OverlayFile {
                path: "/a".into(),
                data: vec![1],
                mode: 0o644,
            },
            OverlayFile {
                path: "/a".into(),
                data: vec![2],
                mode: 0o644,
            },
        ];
        assert!(build_image(None, &out, CAPACITY, &both, &quiet).is_err());
        assert_eq!(std::fs::read(out).unwrap(), b"previous");
        assert_eq!(d.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn incomplete_update_oversized_volume_and_extra_volume_block_repacking() {
        use ubifs::ubi::{UBI_VTBL_RECORD_SIZE, VtblRecord};
        let d = tempfile::tempdir().unwrap();
        let raw = std::fs::read(synthetic_base(d.path())).unwrap();
        let geom = UbiGeometry::from_peb_size(PEB_SIZE, MIN_IO_SIZE);
        let original = VtblRecord::parse(&raw[geom.data_offset as usize..]).unwrap();
        let mut updating = original.clone();
        updating.upd_marker = 1;
        let mut oversized = original.clone();
        oversized.reserved_pebs = (CAPACITY / u64::from(PEB_SIZE)) as u32;
        let mut extra = original;
        extra.name[..4].copy_from_slice(b"more");
        for (slot, record) in [(0, updating), (0, oversized), (1, extra)] {
            let mut damaged = raw.clone();
            for peb in 0..2 {
                let offset = peb * PEB_SIZE as usize
                    + geom.data_offset as usize
                    + slot * UBI_VTBL_RECORD_SIZE;
                damaged[offset..offset + UBI_VTBL_RECORD_SIZE].copy_from_slice(&record.to_bytes());
            }
            Dump::parse(&damaged, geom).expect("well-formed UBI metadata");
            assert!(parse_data_dump(&damaged).is_err());
        }
    }

    #[test]
    fn accept_linux_fixup_flag_but_never_upgrade_the_device_format() {
        let d = tempfile::tempdir().unwrap();
        let base = synthetic_base(d.path());
        let out = d.path().join("out.img");
        let mut raw = std::fs::read(&base).unwrap();
        let dump = parse_data_dump(&raw).unwrap();
        let mut sb = read_superblock(&dump.volume_lebs(0)).unwrap();
        let offset = 2 * PEB_SIZE as usize + dump.geom.data_offset as usize;
        // Literal media flags from Linux, independent of the crate values.
        sb.flags = 0x04;
        raw[offset..offset + ubifs::media::UBIFS_SB_NODE_SZ].copy_from_slice(&sb.to_node(sb.sqnum));
        std::fs::write(&base, &raw).unwrap();
        build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
        let fs = open_image(&out);
        assert_eq!((fs.superblock.fmt_version, fs.superblock.flags), (4, 0x04));
        let saved = std::fs::read(&out).unwrap();
        sb.fmt_version = 5;
        sb.flags = 0x08;
        raw[offset..offset + ubifs::media::UBIFS_SB_NODE_SZ].copy_from_slice(&sb.to_node(sb.sqnum));
        std::fs::write(&base, raw).unwrap();
        assert!(build_image(Some(&base), &out, CAPACITY, &files(), &quiet).is_err());
        assert!(salvage_image(&base, &out, CAPACITY, &files(), &quiet).is_err());
        assert_eq!(std::fs::read(out).unwrap(), saved);
    }

    #[test]
    fn compact_filesystem_can_fit_while_its_journal_cannot() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("image");
        let err = build_image(None, &out, 20 * u64::from(PEB_SIZE), &files(), &quiet).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<DataImageError>(),
            Some(DataImageError::TooBig(_, _))
        ));
        assert!(!out.exists());
    }
}
