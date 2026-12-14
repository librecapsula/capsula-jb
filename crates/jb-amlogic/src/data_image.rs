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
//! the mount path takes the volume size, not the superblock's
//! `leb_cnt` (fs/ubifs/super.c: `c->leb_cnt = c->vi.size`).

use anyhow::{Context, Result, anyhow, ensure};
use jb_core::overlay::{LAYOUT_DIRS, OverlayFile};
use jb_core::progress::{Progress, ProgressFn};
use std::path::Path;
use ubifs::Compr;
use ubifs::media::Superblock;
use ubifs::mkfs;
use ubifs::reader::Ubifs;
use ubifs::tree::{Inode, Kind};
use ubifs::ubi::{Dump, EcHeader, UBI_EC_HDR_SIZE, UbiGeometry};
use ubifs::ubinize;

/// NAND geometry of the Mini: a PEB is 64 pages of 2 KiB (+64 B OOB).
const PEB_SIZE: u32 = 128 * 1024;
const MIN_IO_SIZE: u32 = 2048;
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
        "захват data не читается как UBI/UBIFS: {0}.\n  если раздел не читается — запустите с --format-userdata"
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
    ensure!(
        capacity > 0 && capacity.is_multiple_of(PEB_SIZE as u64),
        "ёмкость раздела не кратна PEB ({capacity} байт)"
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
    let dump_geom = UbiGeometry::from_peb_size(PEB_SIZE, MIN_IO_SIZE);
    let is_repack = base.is_some();

    // The filesystem: patched out of the capture (its own superblock is
    // the source of the parameters), or built fresh from the profile.
    // The tree is a walk::Plan so that hard links in the capture
    // survive the repack.
    let (mut plan, opts, ec, image_seq) = match base {
        Some(dump) => {
            progress(Progress::Step(format!(
                "data: читаю захват {}",
                dump.display()
            )));
            let raw = std::fs::read(dump)
                .with_context(|| format!("чтение захвата {}", dump.display()))?;
            let dump = Dump::parse(&raw, dump_geom)
                .map_err(|e| DataImageError::NotUbifs(e.to_string()))?;
            let lebs = dump.volume_lebs(0);
            // The superblock is parsed directly (the strict open may be
            // skipped by the fsck fallback below).
            let sb = {
                let leb0 = lebs.first().and_then(|l| l.as_ref()).ok_or_else(|| {
                    DataImageError::NotUbifs("leb 0 (superblock) is unmapped".into())
                })?;
                let (node, _) = ubifs::media::parse_node(leb0, leb0.len(), "superblock")
                    .map_err(|e| DataImageError::NotUbifs(e.to_string()))?;
                Superblock::parse(node).map_err(|e| DataImageError::NotUbifs(e.to_string()))?
            };
            ensure!(
                sb.min_io_size == MIN_IO_SIZE && sb.leb_size == leb_size,
                "геометрия захвата (min_io {}, LEB {}) не совпадает с платформой \
                 (min_io {MIN_IO_SIZE}, LEB {leb_size})",
                sb.min_io_size,
                sb.leb_size
            );
            let mut opts = mkfs::Options::new(sb.min_io_size, sb.leb_size, sb.max_leb_cnt);
            opts.log_lebs = Some(sb.log_lebs);
            opts.orph_lebs = sb.orph_lebs;
            opts.fanout = sb.fanout;
            opts.lsave_cnt = sb.lsave_cnt;
            opts.max_bud_bytes = Some(sb.max_bud_bytes);
            opts.default_compr = compr(sb.default_compr)?;
            opts.uuid = sb.uuid;
            opts.fmt_version = sb.fmt_version;
            let (max_ec, image_seq) = scan_ec(&raw, &dump_geom)?;
            // Strict open first; on a broken index — the fsck rebuild
            // (the official fsck.ubifs -y -b salvage: scan without the
            // index, holes become zeros, unreachable files are deleted).
            let plan = match Ubifs::new(lebs.clone()) {
                Ok(fs) => fs.extract_plan()?,
                Err(e) => {
                    progress(Progress::Step(format!(
                        "data: индекс тома не читается ({e}) — восстановление fsck"
                    )));
                    let (plan, report) = ubifs::fsck::rebuild(&lebs)
                        .map_err(|e| DataImageError::NotUbifs(format!("fsck: {e}")))?;
                    progress(Progress::Step(format!(
                        "fsck: узлов {} (мусора {}, невалидных {})",
                        report.nodes_scanned, report.garbage_nodes, report.invalid_nodes
                    )));
                    for p in report.dropped_zero_nlink_files.iter().take(20) {
                        log::warn!("fsck: файл удалён (nlink 0 в захвате): {p}");
                    }
                    if report.dropped_unreachable_inos > 0 {
                        log::warn!(
                            "fsck: удалено недостижимых файлов: {} \
                             (их денты не восстановились — официальное \
                             поведение rebuild без lost+found)",
                            report.dropped_unreachable_inos
                        );
                    }
                    if report.dropped_xattrs > 0 {
                        log::warn!("fsck: отброшено xattr-записей: {}", report.dropped_xattrs);
                    }
                    if report.stale_blocks_dropped > 0 {
                        log::warn!(
                            "fsck: отброшено устаревших блоков (усечение): {}",
                            report.stale_blocks_dropped
                        );
                    }
                    if report.zero_filled_blocks > 0 {
                        log::warn!(
                            "fsck: блоков восстановлено нулями (дыры): {}",
                            report.zero_filled_blocks
                        );
                    }
                    if report.root_created {
                        log::warn!(
                            "fsck: корневого inode не было — создана пустая ФС, \
                             содержимое захвата потеряно"
                        );
                    }
                    plan
                }
            };
            let ec = max_ec
                .checked_add(1)
                .context("счётчик стираний EC в захвате переполнен")?;
            (plan, opts, ec, image_seq)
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
    if is_repack {
        clear_overlay_work(&mut plan)?;
    }
    for f in files {
        inject(&mut plan.root, f, progress)?;
    }
    let image = mkfs::mkfs_plan(&plan, &opts).context("сборка UBIFS")?;
    let lebs = image.to_vec();

    // One dynamic autoresize volume, the stock name: at attach the
    // kernel grows it over every free PEB of the partition.
    let volume = ubinize::Volume {
        vol_type: ubinize::VolType::Dynamic,
        vol_id: 0,
        vol_name: VOLUME_NAME.to_string(),
        vol_alignment: 1,
        vol_flags: Some(ubinize::VolFlags::Autoresize),
        image: Some(lebs),
        bytes: image.geometry.leb_cnt as u64 * leb_size as u64,
    };
    ubi_opts.ec = ec;
    ubi_opts.image_seq = image_seq;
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
    let mut out_bytes = ubi;
    while (out_bytes.len() as u64) < capacity {
        out_bytes.extend_from_slice(&header);
        out_bytes.extend(std::iter::repeat_n(
            0xFF,
            (PEB_SIZE as usize) - UBI_EC_HDR_SIZE,
        ));
    }
    debug_assert_eq!(out_bytes.len() as u64, capacity);
    std::fs::write(out, &out_bytes)?;

    // Self-check: re-read from disk, verify every PEB carries the same
    // EC/image_seq headers, and verify the overlay survived.
    let raw = std::fs::read(out)?;
    ensure!(
        raw.len() as u64 == capacity && raw.len().is_multiple_of(PEB_SIZE as usize),
        "собранный образ имеет неожиданный размер {} (ожидалось {capacity})",
        raw.len()
    );
    for (idx, peb) in raw.chunks(PEB_SIZE as usize).enumerate() {
        let h = EcHeader::parse(peb).map_err(|e| {
            DataImageError::NotUbifs(format!("PEB {idx}: нечитаемый EC-заголовок: {e}"))
        })?;
        ensure!(
            h.image_seq == image_seq,
            "PEB {idx}: image_seq {:#x} не совпал с {image_seq:#x}",
            h.image_seq
        );
        ensure!(h.ec == ec, "PEB {idx}: EC {} не совпал с {ec}", h.ec);
    }
    let dump = Dump::parse(&raw, dump_geom).map_err(|e| DataImageError::NotUbifs(e.to_string()))?;
    let fs =
        Ubifs::new(dump.volume_lebs(0)).map_err(|e| DataImageError::NotUbifs(e.to_string()))?;
    fs.verify()?;
    for f in files {
        let inum = fs
            .lookup(&f.path)
            .map_err(|e| DataImageError::NotUbifs(e.to_string()))?
            .with_context(|| format!("{} не найден в собранном образе", f.path))?;
        let content = fs.read_file(inum, f.data.len() as u64)?;
        ensure!(content == f.data, "{} не совпал после сборки", f.path);
        let ino = fs
            .ino_node(inum)?
            .with_context(|| format!("{}: нет inode в собранном образе", f.path))?;
        ensure!(
            ino.mode & 0o7777 == f.mode & 0o7777,
            "{}: права не совпали после сборки",
            f.path
        );
    }
    progress(Progress::Step("data: проверка пройдена".into()));
    Ok(())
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

/// The largest EC counter and the image sequence number of the capture
/// — the rebuilt PEBs continue the counters instead of resetting them.
/// Multiple non-zero image sequence numbers are corruption, not a value
/// to guess from.
fn scan_ec(raw: &[u8], geom: &UbiGeometry) -> Result<(u64, u32)> {
    let mut max_ec = 0u64;
    let mut image_seq = 0u32;
    for base in (0..raw.len()).step_by(geom.peb_size as usize) {
        if base + geom.peb_size as usize > raw.len() {
            break;
        }
        if let Ok(h) = EcHeader::parse(&raw[base..]) {
            max_ec = max_ec.max(h.ec);
            if h.image_seq != 0 {
                if image_seq == 0 {
                    image_seq = h.image_seq;
                } else if image_seq != h.image_seq {
                    return Err(anyhow!(
                        "конфликт image_seq в захвате: {image_seq:#x} и {:#x}",
                        h.image_seq
                    ));
                }
            }
        }
    }
    Ok((max_ec, image_seq))
}

/// Empty `/overlay/work` while keeping the directory itself (and its
/// mode), preserving `/overlay/upper` and all other files and hardlinks.
/// A repack must never carry previous overlayfs workdir debris into the
/// new image.
fn clear_overlay_work(plan: &mut ubifs::walk::Plan) -> Result<()> {
    use std::collections::HashMap;
    let work_path = vec!["overlay".to_string(), "work".to_string()];
    let work = dir_at(&mut plan.root, &["overlay", "work"])
        .context("поиск каталога /overlay/work в захвате")?;
    let Kind::Dir(children) = &mut work.kind else {
        return Err(anyhow!("/overlay/work в захвате не каталог"));
    };
    let mut removed: HashMap<Vec<String>, Inode> = HashMap::new();
    fn snapshot(
        prefix: &[String],
        children: &[(String, Inode)],
        removed: &mut HashMap<Vec<String>, Inode>,
    ) {
        for (name, ino) in children {
            let mut path = prefix.to_vec();
            path.push(name.clone());
            if !matches!(ino.kind, Kind::Hardlink { .. }) {
                removed.insert(path.clone(), ino.clone());
            }
            if let Kind::Dir(grand) = &ino.kind {
                snapshot(&path, grand, removed);
            }
        }
    }
    snapshot(&work_path, children, &mut removed);
    children.clear();

    fn node_at<'a>(root: &'a Inode, path: &[String]) -> Option<&'a Inode> {
        let mut node = root;
        for comp in path {
            let Kind::Dir(children) = &node.kind else {
                return None;
            };
            let (_, child) = children.iter().find(|(n, _)| n == comp)?;
            node = child;
        }
        Some(node)
    }

    fn replace_first_hardlink(
        node: &mut Inode,
        prefix: &mut Vec<String>,
        target: &[String],
        replacement: &Inode,
    ) -> Option<Vec<String>> {
        let Kind::Dir(children) = &mut node.kind else {
            return None;
        };
        for (name, child) in children.iter_mut() {
            prefix.push(name.clone());
            if matches!(&child.kind, Kind::Hardlink { target: t } if t == target) {
                *child = replacement.clone();
                return Some(prefix.clone());
            }
            if let Some(found) = replace_first_hardlink(child, prefix, target, replacement) {
                return Some(found);
            }
            prefix.pop();
        }
        None
    }

    fn retarget_hardlinks(node: &mut Inode, old: &[String], new: &[String]) {
        if let Kind::Dir(children) = &mut node.kind {
            for (_, child) in children.iter_mut() {
                if let Kind::Hardlink { target } = &mut child.kind
                    && target == old
                {
                    *target = new.to_vec();
                } else {
                    retarget_hardlinks(child, old, new);
                }
            }
        }
    }

    fn count_hardlinks(node: &Inode, target: &[String]) -> u32 {
        let Kind::Dir(children) = &node.kind else {
            return 0;
        };
        children
            .iter()
            .map(|(_, child)| match &child.kind {
                Kind::Hardlink { target: t } if t == target => 1,
                _ => count_hardlinks(child, target),
            })
            .sum()
    }

    fn set_node_nlink(node: &mut Inode, path: &[String], nlink: u32) -> bool {
        let Some((first, rest)) = path.split_first() else {
            node.nlink = nlink;
            return true;
        };
        let Kind::Dir(children) = &mut node.kind else {
            return false;
        };
        let Some(idx) = children.iter().position(|(n, _)| n == first) else {
            return false;
        };
        set_node_nlink(&mut children[idx].1, rest, nlink)
    }

    let mut kept = Vec::with_capacity(plan.link_groups.len());
    for mut group in std::mem::take(&mut plan.link_groups) {
        let still_present = node_at(&plan.root, &group.tree_path)
            .is_some_and(|n| !matches!(n.kind, Kind::Hardlink { .. }));
        if still_present {
            kept.push(group);
            continue;
        }
        let old = group.tree_path.clone();
        let Some(replacement) = removed.get(&old).cloned() else {
            continue;
        };
        let mut prefix = Vec::new();
        if let Some(new_path) =
            replace_first_hardlink(&mut plan.root, &mut prefix, &old, &replacement)
        {
            retarget_hardlinks(&mut plan.root, &old, &new_path);
            group.tree_path = new_path;
            kept.push(group);
        }
    }
    for group in &mut kept {
        let total = 1 + count_hardlinks(&plan.root, &group.tree_path);
        group.nlink = total;
        let _ = set_node_nlink(&mut plan.root, &group.tree_path, total);
    }
    plan.link_groups = kept;
    Ok(())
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
fn dir_at<'a>(node: &'a mut Inode, comps: &[&str]) -> Result<&'a mut Inode> {
    let mut node = node;
    for name in comps {
        if !matches!(node.kind, Kind::Dir(_)) {
            return Err(anyhow!("путь overlay: {name} — не каталог"));
        }
        let Kind::Dir(children) = &mut node.kind else {
            unreachable!("checked above");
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
    Ok(node)
}

/// Insert or replace one overlay file in the tree: create the missing
/// parents, rewrite the content, keep the mode (the owner is root —
/// the same as the ext4 builder's set_owner(0, 0)).
fn inject(root: &mut Inode, f: &OverlayFile, progress: ProgressFn) -> Result<()> {
    let comps: Vec<&str> = f.path.split('/').filter(|s| !s.is_empty()).collect();
    let (name, dirs) = comps.split_last().context("пустой путь overlay-файла")?;
    let dir = dir_at(root, dirs)?;
    let file = Inode::file(f.mode & 0o7777, f.data.clone());
    let Kind::Dir(children) = &mut dir.kind else {
        unreachable!("dir_at returns a directory");
    };
    match children.iter_mut().find(|(n, _)| n == name) {
        Some(slot) => slot.1 = file,
        None => children.push((name.to_string(), file)),
    }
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

    /// Test capacity: 20 PEBs — enough for a small mkfs (up to
    /// MAX_LEB_CNT of the synthetic base) plus the layout volume.
    const CAPACITY: u64 = 20 * PEB_SIZE as u64;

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
        let (geom, leb_size) = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE)
            .geometry()
            .unwrap();
        let mut opts = mkfs::Options::new(MIN_IO_SIZE, leb_size, 64);
        opts.default_compr = Compr::Lzo;
        opts.log_lebs = Some(5);
        opts.orph_lebs = 1;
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
        let image = mkfs::mkfs(&root, &opts).unwrap();
        let volume = ubinize::Volume {
            vol_type: ubinize::VolType::Dynamic,
            vol_id: 0,
            vol_name: VOLUME_NAME.into(),
            vol_alignment: 1,
            vol_flags: None,
            image: Some(image.to_vec()),
            bytes: image.geometry.leb_cnt as u64 * leb_size as u64,
        };
        let mut ubi_opts = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE);
        ubi_opts.ec = 5;
        ubi_opts.image_seq = 0x1234_5678;
        let mut raw = ubinize::build_image(&ubi_opts, &[volume]).unwrap();
        let header = EcHeader {
            ec: 6,
            vid_hdr_offset: geom.vid_hdr_offset,
            data_offset: geom.data_offset,
            image_seq: 0x1234_5678,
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
    fn patch_keeps_stock_content_and_exact_size() {
        let d = tmpdir("patch");
        let base = synthetic_base(&d);
        let out = d.join("userdata.img");
        build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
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
    fn broken_index_capture_is_salvaged_by_fsck() {
        let d = tmpdir("fsck");
        let base = synthetic_base(&d);
        // blank the root index LEB: the strict open refuses, the
        // fsck-rebuild fallback recovers the tree from the scan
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
        let broken = d.join("capture-broken.bin");
        std::fs::write(&broken, &raw).unwrap();

        let out = d.join("userdata.img");
        build_image(Some(&broken), &out, CAPACITY, &files(), &quiet).unwrap();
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

    fn peb_headers(raw: &[u8]) -> Vec<EcHeader> {
        raw.chunks(PEB_SIZE as usize)
            .map(|peb| EcHeader::parse(peb).expect("every PEB has a valid EC header"))
            .collect()
    }

    #[test]
    fn built_image_has_uniform_ec_and_image_seq_across_all_pebs() {
        let d = tmpdir("uniform");
        let base = synthetic_base(&d);
        let out = d.join("userdata.img");
        build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
        let raw = std::fs::read(&out).unwrap();
        let headers = peb_headers(&raw);
        assert_eq!(headers.len(), (CAPACITY / PEB_SIZE as u64) as usize);
        // synthetic_base had max ec 6, image_seq 0x12345678
        assert!(headers.iter().all(|h| h.ec == 7), "{headers:?}");
        assert!(
            headers.iter().all(|h| h.image_seq == 0x1234_5678),
            "{headers:?}"
        );

        // fresh image: uniform too (ec=1, image_seq=0)
        let fresh = d.join("fresh.img");
        build_image(None, &fresh, CAPACITY, &files(), &quiet).unwrap();
        let raw = std::fs::read(&fresh).unwrap();
        let headers = peb_headers(&raw);
        assert!(headers.iter().all(|h| h.ec == 1 && h.image_seq == 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn scan_ec_rejects_conflicting_image_seq_and_build_rejects_ec_overflow() {
        let geom = UbiGeometry::from_peb_size(PEB_SIZE, MIN_IO_SIZE);
        let mk = |ec: u64, seq: u32| {
            EcHeader {
                ec,
                vid_hdr_offset: geom.vid_hdr_offset,
                data_offset: geom.data_offset,
                image_seq: seq,
            }
            .to_bytes()
            .to_vec()
        };
        let mut raw = vec![0xFFu8; 2 * PEB_SIZE as usize];
        raw[..64].copy_from_slice(&mk(3, 0x1111));
        raw[PEB_SIZE as usize..PEB_SIZE as usize + 64].copy_from_slice(&mk(4, 0x2222));
        let err = scan_ec(&raw, &geom).unwrap_err();
        assert!(err.to_string().contains("конфликт image_seq"), "{err}");
        // zero image_seq entries do not conflict with a single non-zero one
        raw[PEB_SIZE as usize..PEB_SIZE as usize + 64].copy_from_slice(&mk(4, 0));
        assert_eq!(scan_ec(&raw, &geom).unwrap(), (4, 0x1111));

        // build_image rejects an EC counter at u64::MAX via checked_add
        let d = tmpdir("ecoverflow");
        let base = synthetic_base(&d);
        let mut base_raw = std::fs::read(&base).unwrap();
        let first = EcHeader {
            ec: u64::MAX,
            vid_hdr_offset: geom.vid_hdr_offset,
            data_offset: geom.data_offset,
            image_seq: 0x1234_5678,
        };
        base_raw[..64].copy_from_slice(&first.to_bytes());
        std::fs::write(&base, &base_raw).unwrap();
        let out = d.join("userdata.img");
        let err = build_image(Some(&base), &out, CAPACITY, &files(), &quiet)
            .expect_err("EC overflow must be rejected");
        assert!(err.to_string().contains("переполнен"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A plan-backed synthetic capture with an overlay/upper, dirty
    /// overlay/work and hardlinks (inside work and outside it).
    fn synthetic_base_with_work_and_links(dir: &Path) -> PathBuf {
        use ubifs::walk::{LinkGroup, Plan};
        let (geom, leb_size) = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE)
            .geometry()
            .unwrap();
        let mut opts = mkfs::Options::new(MIN_IO_SIZE, leb_size, 64);
        opts.default_compr = Compr::Lzo;
        opts.log_lebs = Some(5);
        opts.orph_lebs = 1;
        let upper = Inode::dir(
            0o755,
            vec![(
                "keep.txt".into(),
                Inode::file(0o644, b"upper-keep".to_vec()),
            )],
        );
        let work = Inode::dir(
            0o700,
            vec![
                ("junk.txt".into(), Inode::file(0o644, b"work-junk".to_vec())),
                ("sub".into(), Inode::dir(0o755, vec![])),
                ("wa.txt".into(), Inode::file(0o644, b"work-link".to_vec())),
                (
                    "wb.txt".into(),
                    Inode::with_kind(
                        0o100644,
                        Kind::Hardlink {
                            target: vec!["overlay".into(), "work".into(), "wa.txt".into()],
                        },
                    ),
                ),
            ],
        );
        let stock = Inode::dir(
            0o755,
            vec![
                ("a.txt".into(), Inode::file(0o644, b"linked".to_vec())),
                (
                    "b.txt".into(),
                    Inode::with_kind(
                        0o100644,
                        Kind::Hardlink {
                            target: vec!["stock".into(), "a.txt".into()],
                        },
                    ),
                ),
            ],
        );
        let root = Inode::dir(
            0o755,
            vec![
                (
                    "overlay".into(),
                    Inode::dir(0o755, vec![("upper".into(), upper), ("work".into(), work)]),
                ),
                ("stock".into(), stock),
            ],
        );
        let plan = Plan {
            root,
            link_groups: vec![
                LinkGroup {
                    tree_path: vec!["overlay".into(), "work".into(), "wa.txt".into()],
                    nlink: 2,
                    order_key: 1,
                },
                LinkGroup {
                    tree_path: vec!["stock".into(), "a.txt".into()],
                    nlink: 2,
                    order_key: 2,
                },
            ],
        };
        let image = mkfs::mkfs_plan(&plan, &opts).unwrap();
        let volume = ubinize::Volume {
            vol_type: ubinize::VolType::Dynamic,
            vol_id: 0,
            vol_name: VOLUME_NAME.into(),
            vol_alignment: 1,
            vol_flags: None,
            image: Some(image.to_vec()),
            bytes: image.geometry.leb_cnt as u64 * leb_size as u64,
        };
        let mut ubi_opts = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE);
        ubi_opts.ec = 2;
        ubi_opts.image_seq = 77;
        let mut raw = ubinize::build_image(&ubi_opts, &[volume]).unwrap();
        let header = EcHeader {
            ec: 3,
            vid_hdr_offset: geom.vid_hdr_offset,
            data_offset: geom.data_offset,
            image_seq: 77,
        }
        .to_bytes();
        while (raw.len() as u64) < CAPACITY {
            raw.extend_from_slice(&header);
            raw.extend(std::iter::repeat_n(
                0xFF,
                (PEB_SIZE as usize) - UBI_EC_HDR_SIZE,
            ));
        }
        let path = dir.join("capture-stock.bin");
        std::fs::write(&path, &raw).unwrap();
        path
    }

    #[test]
    fn repack_clears_overlay_work_and_preserves_hardlinks_and_upper() {
        let d = tmpdir("workclear");
        let base = synthetic_base_with_work_and_links(&d);
        let out = d.join("userdata.img");
        build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
        let fs = open_image(&out);
        fs.verify().unwrap();
        assert_overlay(&fs);
        // overlay/upper from the capture survives
        let keep = fs.lookup("/overlay/upper/keep.txt").unwrap().unwrap();
        assert_eq!(
            fs.read_file(keep, b"upper-keep".len() as u64).unwrap(),
            b"upper-keep"
        );
        // overlay/work itself survives with its mode, but all children
        // (including the work-internal hardlink group) are gone
        let work = fs.lookup("/overlay/work").unwrap().unwrap();
        let work_ino = fs.ino_node(work).unwrap().unwrap();
        assert_eq!(work_ino.mode & 0o170000, 0o040000);
        assert_eq!(work_ino.mode & 0o7777, 0o700);
        for gone in [
            "/overlay/work/junk.txt",
            "/overlay/work/sub",
            "/overlay/work/wa.txt",
            "/overlay/work/wb.txt",
        ] {
            assert!(fs.lookup(gone).unwrap().is_none(), "{gone} survived");
        }
        // hardlinks outside /overlay/work survive and still share an inode
        let a = fs.lookup("/stock/a.txt").unwrap().unwrap();
        let b = fs.lookup("/stock/b.txt").unwrap().unwrap();
        assert_eq!(a, b);
        assert_eq!(fs.read_file(b, b"linked".len() as u64).unwrap(), b"linked");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Synthetic capture where each hardlink group has one link inside
    /// /overlay/work and one outside it (in both directions).
    fn synthetic_base_with_cross_work_links(dir: &Path) -> PathBuf {
        use ubifs::walk::{LinkGroup, Plan};
        let (geom, leb_size) = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE)
            .geometry()
            .unwrap();
        let mut opts = mkfs::Options::new(MIN_IO_SIZE, leb_size, 64);
        opts.default_compr = Compr::Lzo;
        opts.log_lebs = Some(5);
        opts.orph_lebs = 1;
        let work = Inode::dir(
            0o755,
            vec![
                (
                    "from_work.txt".into(),
                    Inode::file(0o644, b"from-work-link".to_vec()),
                ),
                (
                    "link_to_before.txt".into(),
                    Inode::with_kind(
                        0o100644,
                        Kind::Hardlink {
                            target: vec!["outside_before".into(), "keep.txt".into()],
                        },
                    ),
                ),
            ],
        );
        // Traversal order (outside_before, overlay/work, outside_after)
        // makes each first occurrence precede its hardlink marker.
        let outside_before = Inode::dir(
            0o755,
            vec![("keep.txt".into(), Inode::file(0o644, b"keep-link".to_vec()))],
        );
        let outside_after = Inode::dir(
            0o755,
            vec![(
                "from_work_out.txt".into(),
                Inode::with_kind(
                    0o100644,
                    Kind::Hardlink {
                        target: vec!["overlay".into(), "work".into(), "from_work.txt".into()],
                    },
                ),
            )],
        );
        let root = Inode::dir(
            0o755,
            vec![
                ("outside_before".into(), outside_before),
                (
                    "overlay".into(),
                    Inode::dir(
                        0o755,
                        vec![
                            ("upper".into(), Inode::dir(0o755, vec![])),
                            ("work".into(), work),
                        ],
                    ),
                ),
                ("outside_after".into(), outside_after),
            ],
        );
        let plan = Plan {
            root,
            link_groups: vec![
                LinkGroup {
                    tree_path: vec!["overlay".into(), "work".into(), "from_work.txt".into()],
                    nlink: 2,
                    order_key: 1,
                },
                LinkGroup {
                    tree_path: vec!["outside_before".into(), "keep.txt".into()],
                    nlink: 2,
                    order_key: 2,
                },
            ],
        };
        let image = mkfs::mkfs_plan(&plan, &opts).unwrap();
        let volume = ubinize::Volume {
            vol_type: ubinize::VolType::Dynamic,
            vol_id: 0,
            vol_name: VOLUME_NAME.into(),
            vol_alignment: 1,
            vol_flags: None,
            image: Some(image.to_vec()),
            bytes: image.geometry.leb_cnt as u64 * leb_size as u64,
        };
        let mut ubi_opts = ubinize::Options::new(PEB_SIZE, MIN_IO_SIZE);
        ubi_opts.ec = 2;
        ubi_opts.image_seq = 78;
        let mut raw = ubinize::build_image(&ubi_opts, &[volume]).unwrap();
        let header = EcHeader {
            ec: 3,
            vid_hdr_offset: geom.vid_hdr_offset,
            data_offset: geom.data_offset,
            image_seq: 78,
        }
        .to_bytes();
        while (raw.len() as u64) < CAPACITY {
            raw.extend_from_slice(&header);
            raw.extend(std::iter::repeat_n(
                0xFF,
                (PEB_SIZE as usize) - UBI_EC_HDR_SIZE,
            ));
        }
        let path = dir.join("capture-cross-links.bin");
        std::fs::write(&path, &raw).unwrap();
        path
    }

    #[test]
    fn repack_drops_work_hardlinks_and_fixes_remaining_nlink_to_one() {
        let d = tmpdir("worknlink");
        let base = synthetic_base_with_cross_work_links(&d);
        let out = d.join("userdata.img");
        build_image(Some(&base), &out, CAPACITY, &files(), &quiet).unwrap();
        let fs = open_image(&out);
        fs.verify().unwrap();
        assert!(fs.lookup("/overlay/work").unwrap().is_some());
        for gone in [
            "/overlay/work/from_work.txt",
            "/overlay/work/link_to_before.txt",
        ] {
            assert!(fs.lookup(gone).unwrap().is_none(), "{gone} survived");
        }
        // One link of each pair was inside work; the surviving outside
        // link must have content and nlink == 1 (no stale nlink == 2).
        for (path, content) in [
            ("/outside_before/keep.txt", b"keep-link".as_slice()),
            (
                "/outside_after/from_work_out.txt",
                b"from-work-link".as_slice(),
            ),
        ] {
            let inum = fs.lookup(path).unwrap().unwrap();
            assert_eq!(
                fs.read_file(inum, content.len() as u64).unwrap(),
                content,
                "{path}"
            );
            let ino = fs.ino_node(inum).unwrap().unwrap();
            assert_eq!(ino.nlink, 1, "{path} nlink after clearing work");
        }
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
}
