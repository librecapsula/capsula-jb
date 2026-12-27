//! Checkpoint capture for A113X (the flasher.sh model): the stock
//! u-boot raises the download window at every power-on (identify is
//! accepted for ~450 ms), but AFTER a session is established it lives
//! while the work goes on — the idle timer (~300–450 ms) is reset by
//! an identify-keepalive between chunks (measured 2026-10-31: 160 MiB
//! in one session, 20 × 8 MiB).
//!
//! Each [`capture_pass`] captures as much as one session allows and
//! saves a checkpoint to disk (the manifest + `.partial` files are
//! the state); a session death returns [`Pass::Interrupted`], and the
//! caller asks for the board to be reconnected and continues from the
//! offset it stopped at. No artificial budgets: the window ends when
//! the session dies.
//!
//! Reads follow flasher.sh: `nand read <ram> <off> <n>` (shell) +
//! `upload mem` (stream) at physical offsets derived from a logical
//! checkpoint and the BBT. The first page of each BL2 copy needs
//! two matching `nand read.raw` reads with OOB stripped before saving.
//! `upload store` cannot be resumed
//! at an offset. The partition table comes from the device: `imgread
//! dtb` reads the DTB of the active boot image (a double read with a
//! comparison), and the parser (the `amlogic::fdt` crate) yields
//! names/sizes checked against the known platform map. The Mini has
//! no GPT — the DTB is the partition table.
//!
//! The manifest (`manifest.json`, schema 3) checks the stored
//! files and keeps the layout taken from the device. The directory
//! layout mirrors the rockchip backup: numbered partition images
//! `NN_<name>.img` (by the position in the normal-partition order),
//! the raw partition-table evidence (`device.dtb` — the Mini has no
//! GPT, the DTB IS the table) plus the human-readable
//! `partition_table.tsv` in the rockchip GPT tsv shape (idx, name,
//! first LBA, sectors — the offsets are page-aligned, so the 512-byte
//! units are exact), the identity files (env.txt / env-export.bin),
//! the AML-reserved areas (captured but never flashed back) and the
//! unified `backup.json` published at completion. There is NO raw
//! NAND dump: nothing consumes it and it doubles the capture.

use amlogic::bbt::{self, BadBlockTable};
use amlogic::{AmlogicSession, Transport, fdt, nand};
use anyhow::{Context, bail, ensure};
use jb_core::backup_store::{BackupStore, CaptureDirectory, file_sha256, safe_capture_name};
use jb_core::progress::{Progress, ProgressFn};
use jb_core::scenario::BackupState;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Names of the normal partitions in logical layout order (the DTB
/// nand_partition, vendor order; bootloader and the AML-reserved
/// ranges come before them and are not part of the DTB).
pub const NORMAL_PARTITIONS: &[&str] = &[
    "tpl", "misc", "boot_a", "boot_b", "system_a", "system_b", "data",
];

/// The image file name of a partition — the rockchip layout
/// (`NN_<name>.img`), numbered by the position in the layout order
/// (the known map `amlogic::PARTITIONS`, which the device map is
/// validated against; bootloader is 01, data is the last).
pub fn image_file(partition: &str) -> String {
    let idx = amlogic::PARTITIONS
        .iter()
        .position(|(n, _, _)| *n == partition)
        .unwrap_or_else(|| panic!("неизвестный раздел {partition}")) as u32
        + 1;
    BackupStore::image_name(idx, partition)
}

/// The human-readable partition table in the rockchip GPT tsv shape:
/// `idx \t name \t first_lba \t sectors` (512-byte units; the NAND
/// offsets and sizes are page-multiples, so the division is exact).
/// Like rockchip's, this is the device truth (the DTB layout), not
/// the captured logical sizes — those live in the manifest.
fn layout_tsv(layout: &Layout) -> String {
    let mut out = String::new();
    for (i, (name, off, size)) in layout.partitions.iter().enumerate() {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            i + 1,
            name,
            off / 512,
            size / 512
        ));
    }
    out
}

/// Size of fip/bootloader on the known platform (the platform gate).
pub const FIP_SIZE: u32 = nand::BOOTLOADER_SIZE;
/// Start of tpl on the known platform: bootloader (2 MiB) + the
/// AML-reserved ranges (6 MiB).
pub const PLATFORM_TPL_START: u32 = 0x80_0000;
/// Size of tpl when the DTB sets it to zero ("until the next one").
const TPL_SIZE: u32 = 0x80_0000;

/// The checkpoint manifest's profile tag: every capture of this board
/// carries it, and only captures with it are accepted on open.
const PROFILE: &str = "capsula-mini-a113x";
/// Current capture manifest schema (schema 2 is legacy: layout offsets
/// were nominal, not BBT-resolved).
const SCHEMA: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Failed,
    Complete,
    Warnings,
}

/// The outcome of one window pass.
#[derive(Debug)]
pub enum Pass {
    /// Everything captured, the manifest finalized and verified.
    Done(BackupReport),
    /// The session died (the window ended); the checkpoint is saved —
    /// reconnect the board and call [`capture_pass`] again.
    Interrupted(String),
}

#[derive(Debug)]
pub struct BackupReport {
    pub path: PathBuf,
    pub status: Status,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRecord {
    name: String,
    expected: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    physical_size: Option<u64>,
    actual: u64,
    sha256: String,
}

/// A partition taken from the device (the device truth at capture
/// time).
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PartitionRecord {
    pub name: String,
    pub off: u32,
    pub physical_size: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    profile: String,
    nand_size: u32,
    page_size: u32,
    oob_size: u32,
    device_read_passes: u32,
    /// The layout taken from the device (after the DTB step).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    layout: Vec<PartitionRecord>,
    /// Reserved AML areas (addresses fixed by the platform).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reserved: Vec<PartitionRecord>,
    status: Status,
    files: Vec<FileRecord>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct Layout {
    partitions: Vec<(String, u32, u32)>,
    reserved: Vec<(String, u32, u32)>,
    nand_size: u32,
}

/// Derive the partition map from the device DTB: fip_size +
/// nand_partition (the strict parser of the amlogic crate), cumulative
/// offsets in vendor order; data fills up the NAND. `tpl_start` is the
/// end of the bootloader+reserved range (platform:
/// [`PLATFORM_TPL_START`]). This is the device truth — no comparison
/// against the known map (the platform gate is [`ensure_platform`]).
fn layout_from_dtb(
    blob: &[u8],
    tpl_start: u32,
    nand_size: u32,
) -> anyhow::Result<Vec<(String, u32, u32)>> {
    let root = fdt::parse(blob).context("DTB устройства не разбирается")?;
    let compatible = root
        .prop("compatible")
        .context("в DTB нет compatible")?
        .to_ascii_lowercase();
    ensure!(
        compatible.windows(7).any(|w| w == b"amlogic")
            && (compatible.windows(3).any(|w| w == b"axg")
                || compatible.windows(4).any(|w| w == b"a113")),
        "DTB не подтверждает A113X/AXG"
    );
    let nodes = root.find_all(&|n: &fdt::Node| {
        n.prop("compatible")
            .is_some_and(|c| c.windows(12).any(|w| w == b"aml_mtd_nand"))
    });
    ensure!(nodes.len() == 1, "в DTB не ровно один aml_mtd_nand");
    let fip =
        fdt::be_u32(nodes[0].prop("fip_size").unwrap_or(&[])).context("в DTB нет fip_size")?;
    ensure!(
        fip > 0 && fip <= tpl_start,
        "некорректный fip_size {fip:#x} в DTB"
    );
    let parts = nodes[0]
        .child("nand_partition")
        .context("в DTB нет nand_partition")?;
    ensure!(
        parts.children.len() == NORMAL_PARTITIONS.len(),
        "в DTB {} узлов nand_partition, ожидается {}",
        parts.children.len(),
        NORMAL_PARTITIONS.len()
    );
    // bootloader and the reserved range are outside the DTB;
    // partitions start at tpl_start
    let mut off = tpl_start;
    let mut out = vec![("bootloader".to_string(), 0, fip)];
    for (i, name) in NORMAL_PARTITIONS.iter().enumerate() {
        let node = &parts.children[i];
        ensure!(
            node.name == *name,
            "в DTB узел {} на месте {}",
            node.name,
            name
        );
        let raw = fdt::be_word(node.prop("size").unwrap_or(&[]))
            .context(format!("в DTB узла {name} нет размера"))?;
        ensure!(
            raw <= u32::MAX as u64,
            "размер {name} в DTB не помещается в u32"
        );
        let mut size = raw as u32;
        if name == &"tpl" {
            if size == 0 {
                // "until the next one": 8 MiB on this platform (flasher VPART)
                size = TPL_SIZE;
            }
        } else if name == &"data" {
            ensure!(size == 0, "неизвестный явный размер data в DTB");
            size = nand_size
                .checked_sub(off)
                .context("разделы не помещаются в NAND")?;
        } else {
            ensure!(size > 0, "нулевой размер {name} в DTB");
        }
        out.push((name.to_string(), off, size));
        off = off
            .checked_add(size)
            .context("переполнение карты разделов")?;
    }
    ensure!(off == nand_size, "карта из DTB не покрывает NAND");
    Ok(out)
}

/// The platform gate: the map from the device must match the known
/// Capsula Mini map — otherwise the read offsets are unreliable, and
/// refusing is better than silently capturing garbage.
fn ensure_platform(partitions: &[(String, u32, u32)]) -> anyhow::Result<()> {
    let known: Vec<(String, u32, u32)> = amlogic::PARTITIONS
        .iter()
        .map(|(n, o, s)| (n.to_string(), *o, *s))
        .collect();
    ensure!(
        partitions == &known[..],
        "карта разделов с устройства не совпала с известной картой \
         Capsula Mini (платформа не опознана): {partitions:?}"
    );
    Ok(())
}

/// Check the *same* geometry during capture, offline validation and
/// preflight. Some loaders compensate only factory bad blocks, while
/// others grow normal partitions on every nonzero _block_isbad result.
/// Never pick a policy based on one partition or combine both maps.
pub(crate) fn checked_layout(
    blob: &[u8],
    bbt: &BadBlockTable,
    mut size: impl FnMut(&str, u32) -> anyhow::Result<usize>,
) -> anyhow::Result<Vec<bbt::ResolvedPartition>> {
    let nominal = layout_from_dtb(blob, PLATFORM_TPL_START, nand::NAND_SIZE)?;
    ensure_platform(&nominal)?;
    ensure!(
        bbt.good_bytes_in(bbt::BBT_RSV_OFF, bbt::BBT_RSV_LEN)? == bbt::BBT_RSV_LEN,
        "плохой блок в области BBT, физические копии не подтверждены"
    );
    let mut maps = Vec::new();
    for compensate_used in [false, true] {
        if let Ok(map) = bbt.resolve_layout(&nominal, nand::NAND_SIZE, compensate_used)
            && !maps.contains(&map)
        {
            maps.push(map);
        }
    }
    ensure!(
        !maps.is_empty(),
        "по BBT разделы не помещаются в NAND или нет исправных блоков"
    );
    for (i, &name) in NORMAL_PARTITIONS.iter().enumerate() {
        let idx = i + 1;
        let bound = maps.iter().map(|m| m[idx].physical_size).max().unwrap();
        let actual = size(name, bound).with_context(|| format!("store size {name}"))?;
        let expected = maps[0][idx].logical_size;
        maps.retain(|m| m[idx].logical_size as usize == actual);
        ensure!(
            !maps.is_empty(),
            "раздел {name}: store size {actual:#x} не совпал с ёмкостью по BBT ({expected:#x})"
        );
    }
    ensure!(
        maps.len() == 1,
        "неоднозначная разметка NAND по BBT и store size"
    );
    Ok(maps.remove(0))
}

#[cfg(test)]
pub(crate) fn resolve_device_layout(
    blob: &[u8],
    bbt: &BadBlockTable,
) -> anyhow::Result<Vec<bbt::ResolvedPartition>> {
    let nominal = layout_from_dtb(blob, PLATFORM_TPL_START, nand::NAND_SIZE)?;
    ensure_platform(&nominal)?;
    Ok(bbt.resolve_partitions(&nominal, nand::NAND_SIZE)?)
}

impl Layout {
    fn to_records(&self) -> Vec<PartitionRecord> {
        self.partitions
            .iter()
            .map(|(name, off, size)| PartitionRecord {
                name: name.clone(),
                off: *off,
                physical_size: *size,
            })
            .collect()
    }

    fn from_records(
        partitions: &[PartitionRecord],
        reserved: &[PartitionRecord],
        nand_size: u32,
    ) -> Layout {
        Layout {
            partitions: partitions
                .iter()
                .map(|r| (r.name.clone(), r.off, r.physical_size))
                .collect(),
            reserved: reserved
                .iter()
                .map(|r| (r.name.clone(), r.off, r.physical_size))
                .collect(),
            nand_size,
        }
    }
}

/// The device within one session. All methods are short; transport
/// errors are a normal window end, intercepted by drive.
trait Device {
    fn partition_size(&mut self, name: &str, max_physical: u32) -> anyhow::Result<usize>;
    fn env(&mut self) -> anyhow::Result<Vec<u8>>;
    /// Four reserved BBT PEBs. Never synthesize missing pages.
    fn bbt(&mut self) -> anyhow::Result<Vec<u8>>;
    /// The DTB of the active boot image (the device partition table).
    fn dtb(&mut self, slot: &str) -> anyhow::Result<Vec<u8>>;
    /// Read a logical range of a partition through BBT good runs.
    #[allow(clippy::too_many_arguments)]
    fn read_partition(
        &mut self,
        bbt: &BadBlockTable,
        part_off: u32,
        part_phys_len: u32,
        logical_start: u32,
        logical_len: u32,
        out: &mut dyn Write,
        progress: &dyn Fn(usize),
    ) -> anyhow::Result<usize>;
}

impl<T: Transport> Device for AmlogicSession<T> {
    fn partition_size(&mut self, name: &str, max_physical: u32) -> anyhow::Result<usize> {
        Ok(self.partition_readable_size_bounded(name, max_physical)?)
    }

    fn env(&mut self) -> anyhow::Result<Vec<u8>> {
        crate::env::capture_env_raw(self)
    }

    fn bbt(&mut self) -> anyhow::Result<Vec<u8>> {
        Ok(self.read_bbt_reserved()?)
    }

    fn dtb(&mut self, slot: &str) -> anyhow::Result<Vec<u8>> {
        Ok(self.read_dtb(slot)?)
    }

    #[allow(clippy::too_many_arguments)]
    fn read_partition(
        &mut self,
        bbt: &BadBlockTable,
        part_off: u32,
        part_phys_len: u32,
        logical_start: u32,
        logical_len: u32,
        out: &mut dyn Write,
        progress: &dyn Fn(usize),
    ) -> anyhow::Result<usize> {
        if part_off == 0 && part_phys_len == nand::BOOTLOADER_SIZE {
            return Ok(self.read_bootloader(bbt, logical_start, logical_len, out, progress)?);
        }
        let n = self.read_nand_good_runs(
            bbt,
            part_off,
            part_phys_len,
            logical_start,
            logical_len,
            out,
            progress,
        )?;
        Ok(n)
    }
}

/// The column's identity: the `deviceid` from the u-boot environment
/// (the board's key store — device-unique and stable), the analog of
/// the rockchip columns' serial and the key of the backup directory;
/// in bootargs it also shows up as `androidboot.deviceid`.
pub fn device_id(env_raw: &[u8]) -> anyhow::Result<String> {
    let text = environment_text(env_raw)?;
    let raw = text
        .lines()
        .find_map(|l| l.strip_prefix("deviceid="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("в окружении нет deviceid — колонку не опознать")?;
    ensure!(
        (8..=32).contains(&raw.len()) && raw.chars().all(|c| c.is_ascii_hexdigit()),
        "некорректный deviceid {raw:?}"
    );
    Ok(raw.to_ascii_uppercase())
}

fn fresh_manifest() -> Manifest {
    Manifest {
        schema: SCHEMA,
        profile: PROFILE.into(),
        nand_size: nand::NAND_SIZE,
        page_size: nand::PAGE_SIZE,
        oob_size: nand::OOB_SIZE,
        device_read_passes: 1,
        layout: vec![],
        reserved: vec![],
        status: Status::Running,
        files: vec![],
        error: None,
    }
}

/// The result of opening a capture directory.
#[derive(Debug)]
pub enum OpenedCapture {
    /// The capture is not finished — run [`capture_pass`] on this
    /// directory (new, or resumable from the checkpoint of previous
    /// runs).
    Run(PathBuf),
    /// A full verified capture is already in the directory — nothing
    /// left to capture.
    Done(BackupReport),
}

fn peek_manifest(dir: &Path) -> Option<Manifest> {
    serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).ok()?).ok()
}

/// Read the checkpoint status without creating or verifying a capture.
pub fn peek_status(parent: &Path, deviceid: &str) -> Option<(PathBuf, Status)> {
    let dir = parent.join(deviceid);
    let status = peek_manifest(&dir)?.status;
    Some((dir, status))
}

/// A checkpoint alone cannot be restored. Check the published inventory
/// here and leave expensive checksum verification to the operation itself.
pub(crate) fn peek_backup_state(parent: &Path, deviceid: &str) -> BackupState {
    let dir = parent.join(deviceid);
    let Some(m) = peek_manifest(&dir) else {
        return BackupState::None;
    };
    if matches!(m.status, Status::Running | Status::Failed) {
        return BackupState::Incomplete {
            resumable: m.status == Status::Running,
        };
    }
    let Some(entry) = jb_core::backup_catalog::read(&dir) else {
        return BackupState::None;
    };
    if check_catalog(&m, &entry).is_err() {
        return BackupState::None;
    }
    if m.status == Status::Complete {
        BackupState::Verified { dir }
    } else {
        let mut why = entry.manifest.notes;
        if why.is_empty() {
            why.push("захват снят с оговорками".into());
        }
        BackupState::Unusable { dir, why }
    }
}

/// The v2 role of a non-partition capture file.
fn v2_role(file: &str) -> &'static str {
    if file.starts_with("reserved-") {
        "reserved"
    } else {
        match file {
            "env-export.bin" => "env",
            "env.txt" => "env-text",
            "device.dtb" => "dtb",
            "partition_table.tsv" => "partition-table",
            _ => "other",
        }
    }
}

/// Is this a numbered partition image (`NN_<name>.img` of a known
/// partition)? Returns the partition name.
fn partition_of_image(file: &str) -> Option<&'static str> {
    let stem = file.strip_suffix(".img")?;
    let (_, name) = stem.split_once('_')?;
    amlogic::PARTITIONS
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(n, _, _)| *n)
}

/// Publish the unified v2 backup manifest (`backup.json`,
/// [`jb_core::backup_catalog`]) for a FINISHED capture, built from the
/// schema manifest. Always verifies `manifest.json` first (including
/// layout, BBT and checksums), even when a `backup.json` already
/// exists — a tampered or legacy bad-block capture must not be
/// republished blindly.
pub fn publish_v2(path: &Path) -> anyhow::Result<Option<jb_core::backup_catalog::BackupEntry>> {
    publish_v2_after_verify(path, &load_verified_manifest(path)?)
}

/// Publish v2 after the caller already verified the manifest (the
/// capture finalize path and `open_or_start`). An existing `backup.json`
/// is only returned because the manifest was verified by this caller.
fn publish_v2_after_verify(
    path: &Path,
    m: &Manifest,
) -> anyhow::Result<Option<jb_core::backup_catalog::BackupEntry>> {
    use jb_core::backup_catalog as catalog;
    if path.join(catalog::MANIFEST).is_file() {
        let entry = catalog::read(path).context("backup.json не читается")?;
        check_catalog(m, &entry)?;
        return Ok(Some(entry));
    }
    anyhow::ensure!(
        matches!(m.status, Status::Complete | Status::Warnings),
        "v2 публикуется только для завершённого захвата (сейчас {:?})",
        m.status
    );
    let mut images = Vec::new();
    let mut extras = Vec::new();
    for f in &m.files {
        let partition = partition_of_image(f.name.trim_end_matches(".partial"));
        match partition {
            Some(p) => images.push(catalog::ImageEntry {
                partition: p.to_string(),
                file: f.name.clone(),
                sha256: f.sha256.clone(),
                size: f.actual,
                // an under-read partition (bad blocks) is noted
                complete: f.actual == f.expected,
            }),
            _ => extras.push(catalog::FileEntry {
                file: f.name.clone(),
                sha256: f.sha256.clone(),
                size: f.actual,
                role: v2_role(&f.name).to_string(),
            }),
        }
    }
    let shortened: Vec<String> = images
        .iter()
        .filter(|i| !i.complete)
        .map(|i| i.partition.clone())
        .collect();
    let (status, notes) = if m.status == Status::Complete {
        (catalog::Status::Complete, vec![])
    } else {
        (
            catalog::Status::Partial,
            vec![format!(
                "захват с укороченными разделами (бед-блоки): {}",
                shortened.join(", ")
            )],
        )
    };
    let manifest = catalog::BackupManifest {
        format: catalog::FORMAT,
        model: jb_core::model::Model::CapsulaMiniAmlogic,
        key: path
            .file_name()
            .map(|k| k.to_string_lossy().into_owned())
            .unwrap_or_default(),
        created_utc: jb_core::format::utc_now_iso(),
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        status,
        notes,
        images,
        extras,
    };
    Ok(Some(catalog::publish(path, manifest)?))
}

fn start_capture(parent: &Path, id: &str, env_raw: &[u8]) -> anyhow::Result<OpenedCapture> {
    let dir = CaptureDirectory::create_with_name(parent, id)?;
    let mut m = fresh_manifest();
    let text = environment_text(env_raw)?;
    bytes(&dir, &mut m, "env-export.bin", env_raw)?;
    bytes(&dir, &mut m, "env.txt", text.as_bytes())?;
    save_manifest(&dir, &m)?;
    Ok(OpenedCapture::Run(dir.path().into()))
}

/// Open (or create) the backup directory by deviceid — the per-model
/// v2 layout is the caller's business (`backup/capsule-mini/<id>/`).
/// The environment is read from the device exactly once per run (the
/// caller passes it here) and is written into the directory right
/// away, so `drive()` skips that step. Behavior with an existing
/// directory:
/// - a full and verified capture — [`OpenedCapture::Done`];
/// - unfinished (`Running`) — continues from the checkpoint; the
///   environment in the directory is checked against the deviceid of
///   the freshly read one (someone else's directory is refused —
///   continuing someone else's capture is not allowed);
/// - an old-format capture (plain `<partition>.bin` names, the raw
///   NAND dump) — refused: no migration, the backup is re-taken;
/// - `Failed` — preserve this device's unpublished attempt separately
///   and start fresh. Never resume it or move a published backup.
pub fn open_or_start(parent: &Path, env_raw: &[u8]) -> anyhow::Result<OpenedCapture> {
    let id = device_id(env_raw)?;
    let dir_path = parent.join(&id);
    if !dir_path.exists() {
        return start_capture(parent, &id, env_raw);
    }
    // a pre-v2 capture (files named <partition>.bin / the raw NAND
    // dump): not migrated — the backup is simpler to re-take
    let legacy_names: Vec<String> = ["nand-full.raw.bin".to_string()]
        .into_iter()
        .chain(
            amlogic::PARTITIONS
                .iter()
                .map(|(n, _, _)| format!("{n}.bin")),
        )
        .collect();
    let legacy_marker = legacy_names
        .iter()
        .any(|n| dir_path.join(n).is_file() || dir_path.join(format!("{n}.partial")).is_file());
    ensure!(
        !legacy_marker,
        "каталог {} — захват старого формата (v1); миграции нет, \
         переместите каталог, чтобы снять новый бэкап",
        dir_path.display()
    );
    // the directory already exists — parse its state
    let mp = dir_path.join("manifest.json");
    ensure!(
        mp.is_file(),
        "каталог {} есть, но манифеста в нём нет — разберитесь вручную",
        dir_path.display()
    );
    let m: Manifest = serde_json::from_slice(&std::fs::read(&mp)?)
        .with_context(|| format!("манифест в {} не читается", dir_path.display()))?;
    ensure!(
        matches!(m.schema, 2 | SCHEMA) && m.profile == PROFILE,
        "каталог {} чужой схемы ({} schema {}) — разберитесь вручную",
        dir_path.display(),
        m.profile,
        m.schema
    );
    if matches!(m.status, Status::Failed | Status::Running) {
        ensure!(
            !dir_path
                .join(jb_core::backup_catalog::MANIFEST)
                .try_exists()?,
            "в каталоге {} есть backup.json, но захват не завершён. Проверьте файлы вручную",
            dir_path.display()
        );
    }
    match m.status {
        Status::Complete | Status::Warnings | Status::Failed => {
            let key = dir_path
                .file_name()
                .and_then(|k| k.to_str())
                .unwrap_or_default();
            let stored_raw = std::fs::read(dir_path.join("env-export.bin")).with_context(|| {
                format!(
                    "в каталоге {} нет env-export.bin — проверить колонку нельзя",
                    dir_path.display()
                )
            })?;
            let stored_id =
                device_id(&stored_raw).context("deviceid в сохранённом env-export.bin")?;
            ensure!(
                key == id && stored_id == id,
                "каталог {} принадлежит колонке {stored_id}, а на шине {id} — \
                 использовать чужой захват нельзя",
                dir_path.display()
            );
            if m.status == Status::Failed {
                ensure!(
                    m.schema == SCHEMA,
                    "сохраните каталог старого захвата отдельно"
                );
                let failed = CaptureDirectory::open(&dir_path)?;
                let archive = CaptureDirectory::create(parent, "failed")?;
                let saved = archive.path().join(&id);
                std::fs::rename(failed.path(), &saved)
                    .context("не удалось сохранить файлы неудачной попытки")?;
                log::info!("файлы неудачной попытки сохранены в {}", saved.display());
                return start_capture(parent, &id, env_raw);
            }
            let report = verify(&dir_path)?;
            // a capture finished by an older build has no v2 manifest
            // yet — publish it from the verified manifest (instant)
            publish_v2_after_verify(&dir_path, &m)
                .context("проверка или публикация backup.json")?;
            Ok(OpenedCapture::Done(report))
        }
        Status::Running => {
            ensure!(
                m.schema == SCHEMA,
                "незавершённый захват в {} старого формата (schema {}): \
                 продолжить его нельзя, сохраните каталог отдельно и снимите новый бэкап",
                dir_path.display(),
                m.schema
            );
            // someone else's directory is not continued: the deviceid
            // of the stored environment is checked against the one
            // just read
            match std::fs::read(dir_path.join("env-export.bin")) {
                Ok(raw) => {
                    let recorded = device_id(&raw)?;
                    ensure!(
                        recorded == id,
                        "каталог {} принадлежит колонке {}, а на шине {id} — \
                         продолжать чужой захват нельзя",
                        dir_path.display(),
                        recorded
                    );
                }
                // an old unfinished capture without an environment —
                // append the fresh one (the deviceid already matched
                // via the directory name)
                Err(_) => {
                    let dir = CaptureDirectory::open(&dir_path)?;
                    let mut m = m;
                    let text = environment_text(env_raw)?.to_string();
                    bytes(&dir, &mut m, "env-export.bin", env_raw)?;
                    bytes(&dir, &mut m, "env.txt", text.as_bytes())?;
                    save_manifest(&dir, &m)?;
                }
            }
            Ok(OpenedCapture::Run(dir_path))
        }
    }
}

/// One window pass: continue the capture from the checkpoint in
/// `dir_path`. The pass lasts until the capture is complete or the
/// session dies; when the session dies, [`Pass::Interrupted`] is
/// returned with the checkpoint saved.
pub fn capture_pass<T: Transport>(
    session: &mut AmlogicSession<T>,
    dir_path: &Path,
    progress: ProgressFn,
) -> anyhow::Result<Pass> {
    let dir = CaptureDirectory::open(dir_path)?;
    let mut m: Manifest = serde_json::from_slice(&std::fs::read(dir_path.join("manifest.json"))?)
        .context("манифест захвата не читается")?;
    ensure!(
        m.schema == SCHEMA && m.profile == PROFILE,
        "неподдерживаемая схема захвата"
    );
    ensure!(
        m.status == Status::Running,
        "захват уже завершён, продолжать нечего"
    );
    let outcome = drive(session, &dir, &mut m, progress);
    match outcome {
        Ok(()) => {
            m.status = if m.files.iter().any(|f| f.actual != f.expected) {
                Status::Warnings
            } else {
                Status::Complete
            };
            validate(dir.path(), &m)?;
            let sums = m
                .files
                .iter()
                .map(|f| format!("{}  {}\n", f.sha256, f.name))
                .collect::<String>();
            dir.write_file("SHA256SUMS.txt", sums.as_bytes())?;
            save_manifest(&dir, &m)?;
            // the unified v2 publication — the last step of a capture
            publish_v2_after_verify(dir.path(), &m).context("публикация backup.json")?;
            Ok(Pass::Done(BackupReport {
                path: dir.path().into(),
                status: m.status,
            }))
        }
        Err(DriveError::Window(reason)) => {
            save_manifest(&dir, &m)?;
            Ok(Pass::Interrupted(reason))
        }
        Err(DriveError::Fatal(error)) => {
            m.status = Status::Failed;
            m.error = Some(format!("{error:#}"));
            save_manifest(&dir, &m)?;
            Err(error)
        }
    }
}

/// Pass errors: a window end (normal, the checkpoint is saved) versus
/// a fatal one (disk/manifest — status Failed).
#[derive(Debug)]
enum DriveError {
    Window(String),
    Fatal(anyhow::Error),
}
impl DriveError {
    fn device(e: anyhow::Error) -> Self {
        if e.downcast_ref::<amlogic::Error>()
            .is_some_and(amlogic::Error::is_transport_loss)
        {
            Self::Window(format!("{e:#}"))
        } else {
            Self::Fatal(e)
        }
    }

    fn fatal<E: Into<anyhow::Error>>(e: E) -> Self {
        DriveError::Fatal(e.into())
    }
}

fn find_record<'a>(m: &'a Manifest, base: &str) -> Option<&'a FileRecord> {
    let partial = format!("{base}.partial");
    m.files.iter().find(|f| f.name == base || f.name == partial)
}

fn partial_len(dir: &CaptureDirectory, partial: &str) -> u64 {
    std::fs::symlink_metadata(dir.path().join(partial))
        .map(|md| md.len())
        .unwrap_or(0)
}

/// Checkpoint recording based on what is on disk: hash + actual size;
/// a complete file is published (`.partial` → final name).
/// Idempotent: an already published file is re-recorded without
/// renaming.
fn record(
    dir: &CaptureDirectory,
    m: &mut Manifest,
    base: &str,
    expected: u64,
    physical_size: Option<u64>,
) -> anyhow::Result<()> {
    let partial = format!("{base}.partial");
    let published = std::fs::symlink_metadata(dir.path().join(base)).is_ok();
    let actual = if published {
        std::fs::symlink_metadata(dir.path().join(base))?.len()
    } else {
        partial_len(dir, &partial)
    };
    ensure!(actual <= expected, "файл {base} больше ожидаемого");
    ensure!(
        published || std::fs::symlink_metadata(dir.path().join(&partial))?.is_file(),
        "нет файла чекпоинта {partial}"
    );
    let source = if published { base } else { &partial };
    let hash = file_sha256(&dir.path().join(source))?;
    let rec = FileRecord {
        name: if actual == expected {
            base.to_string()
        } else {
            partial.clone()
        },
        expected,
        physical_size,
        actual,
        sha256: hash,
    };
    match m
        .files
        .iter()
        .position(|f| f.name == base || f.name == partial)
    {
        Some(i) => m.files[i] = rec,
        None => m.files.push(rec),
    }
    if actual == expected && !published {
        dir.publish_partial(&partial, base)?;
    }
    save_manifest(dir, m)
}

fn bytes(dir: &CaptureDirectory, m: &mut Manifest, name: &str, data: &[u8]) -> anyhow::Result<()> {
    let partial = format!("{name}.partial");
    let mut f = dir.create_file(&partial)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    record(dir, m, name, data.len() as u64, None)
}

pub(crate) fn environment_text(raw: &[u8]) -> anyhow::Result<&str> {
    ensure!(raw.len() == amlogic::ENV_SIZE, "короткий снимок окружения");
    let end = raw
        .iter()
        .position(|b| *b == 0)
        .context("окружение не завершено NUL")?;
    let text = std::str::from_utf8(&raw[..end]).context("окружение не в UTF-8")?;
    ensure!(
        text.lines().any(|line| line
            .split_once('=')
            .is_some_and(|(key, _)| !key.is_empty() && !key.chars().any(char::is_whitespace))),
        "некорректный экспорт окружения: нет записей key=value"
    );
    Ok(text)
}

/// The slot of the active boot image from the environment text
/// (boot_part); without an environment — boot_a/boot_b in order, the
/// first one whose `imgread dtb` answers.
pub(crate) fn dtb_slots(env_text: Option<&str>) -> Vec<&'static str> {
    let mut slots: Vec<&'static str> = Vec::new();
    if let Some(text) = env_text
        && let Some(slot) = text
            .lines()
            .find_map(|l| l.strip_prefix("boot_part="))
            .map(str::trim)
    {
        if slot == "boot_a" {
            slots.push("boot_a");
        } else if slot == "boot_b" {
            slots.push("boot_b");
        }
    }
    for s in ["boot_a", "boot_b"] {
        if !slots.contains(&s) {
            slots.push(s);
        }
    }
    slots
}

/// Description of one capture item (a partition or reserved area).
struct Item<'a> {
    base: &'a str,
    label: &'a str,
    expected: u64,
    off: u32,
    physical: Option<u64>,
    bbt: &'a BadBlockTable,
    phys_len: u32,
}

/// One capture item: continue from the checkpoint until the end or
/// until the session dies.
fn capture_item(
    dev: &mut impl Device,
    dir: &CaptureDirectory,
    m: &mut Manifest,
    progress: ProgressFn,
    item: Item<'_>,
) -> Result<(), DriveError> {
    let Item {
        base,
        label,
        expected,
        off,
        physical,
        bbt,
        phys_len,
    } = item;
    // Never re-hash modified bytes as a new, trusted checkpoint. A
    // process crash may leave an uncommitted suffix on disk; re-read
    // it from NAND, starting at the last confirmed complete page.
    let partial = format!("{base}.partial");
    let partial_path = dir.path().join(&partial);
    let partial_exists = std::fs::symlink_metadata(&partial_path).is_ok();
    let mut cur = partial_len(dir, &partial);
    let saved = find_record(m, base);
    let resume = || -> anyhow::Result<()> {
        ensure!(
            expected > 0 && cur <= expected,
            "неверная длина чекпоинта {base}"
        );
        if partial_exists {
            ensure!(
                std::fs::symlink_metadata(&partial_path)?.is_file(),
                "неверный файл {partial}"
            );
        }
        let final_path = dir.path().join(base);
        if let Some(r) = saved {
            ensure!(
                r.expected == expected && r.actual <= expected && r.physical_size == physical,
                "геометрия чекпоинта {base} изменилась"
            );
            if r.actual == expected {
                let meta = std::fs::symlink_metadata(&final_path)?;
                ensure!(
                    !partial_exists
                        && meta.is_file()
                        && meta.len() == expected
                        && file_sha256(&final_path)? == r.sha256,
                    "опубликованный файл {base} изменился"
                );
                return Ok(());
            }
            ensure!(
                partial_exists && cur >= r.actual,
                "утрачена часть чекпоинта {base}"
            );
            if cur > r.actual {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&partial_path)?
                    .set_len(r.actual)?;
            }
            ensure!(
                file_sha256(&partial_path)? == r.sha256,
                "контрольная сумма чекпоинта {base} не сошлась"
            );
        } else {
            ensure!(cur == 0, "нет контрольной суммы для {partial}");
        }
        ensure!(!final_path.try_exists()?, "неожиданный файл {base}");
        Ok(())
    };
    resume().map_err(DriveError::Fatal)?;
    if let Some(r) = saved {
        if r.actual == expected {
            return Ok(());
        }
        cur = r.actual;
    }
    let align = u64::from(nand::PAGE_SIZE);
    let rem = cur % align;
    if rem != 0 {
        let aligned = cur - rem;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(&partial))
            .map_err(|e| DriveError::Fatal(e.into()))?;
        f.set_len(aligned)
            .map_err(|e| DriveError::Fatal(e.into()))?;
        f.sync_all().map_err(|e| DriveError::Fatal(e.into()))?;
        cur = aligned;
    }
    if saved.is_none() || rem != 0 {
        if !partial_exists {
            // create_new: the first chunk of this item
            dir.create_file(&partial).map_err(DriveError::fatal)?;
        }
        record(dir, m, base, expected, physical).map_err(DriveError::Fatal)?;
    }
    progress(Progress::TransferStart {
        name: label.into(),
        bytes: expected,
    });
    let read = (|| -> Result<(), DriveError> {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(&partial))
            .map_err(|e| DriveError::Fatal(e.into()))?;
        let on_progress = |n: usize| {
            progress(Progress::TransferProgress {
                name: label.into(),
                done: cur + n as u64,
                total: expected,
            });
        };
        let logical_start = u32::try_from(cur)
            .map_err(|_| DriveError::fatal(anyhow::anyhow!("checkpoint offset overflow")))?;
        let logical_len = u32::try_from(expected - cur)
            .map_err(|_| DriveError::fatal(anyhow::anyhow!("checkpoint length overflow")))?;
        let got = dev.read_partition(
            bbt,
            off,
            phys_len,
            logical_start,
            logical_len,
            &mut f,
            &|n| on_progress(n),
        );
        // the received prefix is synced even on a USB error
        let synced = f.sync_all();
        match (got, synced) {
            (Ok(_), Ok(())) => Ok(()),
            (Ok(_), Err(e)) | (_, Err(e)) => Err(DriveError::Fatal(e.into())),
            (Err(dev_err), Ok(())) => Err(DriveError::device(
                dev_err.context(format!("{label}: чтение прервано")),
            )),
        }
    })();
    match read {
        Ok(()) => {}
        // window end: the prefix checkpoint is recorded anyway
        Err(e @ DriveError::Window(_)) => {
            record(dir, m, base, expected, physical).map_err(DriveError::Fatal)?;
            return Err(e);
        }
        Err(e) => return Err(e),
    }
    // checkpoint based on what is on disk: after success and after a
    // window death alike
    let on_disk = partial_len(dir, &partial);
    record(dir, m, base, expected, physical).map_err(DriveError::Fatal)?;
    if on_disk < expected {
        Err(DriveError::Window(format!(
            "{label}: снято {on_disk:#x} из {expected:#x} — сессия умерла"
        )))
    } else {
        progress(Progress::TransferDone { name: label.into() });
        Ok(())
    }
}

fn reserved_records() -> Vec<PartitionRecord> {
    nand::RESERVED
        .iter()
        .map(|(n, o, s)| PartitionRecord {
            name: n.to_string(),
            off: *o,
            physical_size: *s,
        })
        .collect()
}

fn drive(
    dev: &mut impl Device,
    dir: &CaptureDirectory,
    m: &mut Manifest,
    progress: ProgressFn,
) -> Result<(), DriveError> {
    // 1. Environment — once per capture, before the partitions (the
    // slot is taken from it).
    let env_text = if find_record(m, "env.txt").is_none() {
        progress(Progress::Step(
            "считываю окружение загрузчика (u-boot)".into(),
        ));
        let env = dev
            .env()
            .map_err(|e| DriveError::Window(format!("съём окружения не удался (окно?): {e:#}")))?;
        if env.len() != amlogic::ENV_SIZE {
            return Err(DriveError::fatal(anyhow::anyhow!(
                "короткий снимок окружения"
            )));
        }
        bytes(dir, m, "env-export.bin", &env).map_err(DriveError::Fatal)?;
        let text = environment_text(&env)
            .map_err(DriveError::Fatal)?
            .to_string();
        bytes(dir, m, "env.txt", text.as_bytes()).map_err(DriveError::Fatal)?;
        Some(text)
    } else {
        // Re-read and verify the board identity on every pass before
        // resuming a checkpoint: two boards with identical/empty BBT
        // must not be mixed into one capture.
        let stored_raw = std::fs::read(dir.path().join("env-export.bin")).map_err(|e| {
            DriveError::fatal(anyhow::anyhow!(
                "в захвате нет env-export.bin для проверки колонки: {e}"
            ))
        })?;
        let stored_id = device_id(&stored_raw).map_err(DriveError::fatal)?;
        let live_env = dev.env().map_err(|e| {
            DriveError::Window(format!(
                "съём окружения для проверки колонки не удался (окно?): {e:#}"
            ))
        })?;
        if live_env.len() != amlogic::ENV_SIZE {
            return Err(DriveError::fatal(anyhow::anyhow!(
                "короткий снимок окружения при возобновлении"
            )));
        }
        let live_id = device_id(&live_env).map_err(|e| {
            DriveError::fatal(anyhow::anyhow!(
                "окружение на шине не опознаёт колонку: {e}"
            ))
        })?;
        if live_id != stored_id {
            return Err(DriveError::fatal(anyhow::anyhow!(
                "после переподключения на шине другая колонка ({live_id} вместо {stored_id}) — \
                 продолжать захват нельзя"
            )));
        }
        std::fs::read_to_string(dir.path().join("env.txt")).ok()
    };

    // 2. BBT + DTB + resolved physical layout, before any partition.
    progress(Progress::Step("читаю таблицу бед-блоков (BBT)".into()));
    let bbt_raw = dev
        .bbt()
        .context("чтение BBT")
        .map_err(DriveError::device)?;
    if bbt_raw.len() != bbt::BBT_RSV_LEN as usize {
        return Err(DriveError::fatal(anyhow::anyhow!(
            "некорректный размер BBT: {:#x} (ожидалось {:#x})",
            bbt_raw.len(),
            bbt::BBT_RSV_LEN
        )));
    }
    let bbt = BadBlockTable::parse_rsv(&bbt_raw).map_err(DriveError::fatal)?;
    let bbt_path = dir.path().join("reserved-bbt.bin");
    if bbt_path.is_file() {
        let saved = std::fs::read(&bbt_path).map_err(DriveError::fatal)?;
        if saved != bbt_raw {
            return Err(DriveError::fatal(anyhow::anyhow!(
                "BBT изменился между проходами захвата — сохраните каталог отдельно и снимите новый бэкап"
            )));
        }
        if find_record(m, "reserved-bbt.bin").is_none() {
            record(dir, m, "reserved-bbt.bin", bbt::BBT_RSV_LEN as u64, None)
                .map_err(DriveError::Fatal)?;
        }
    } else {
        bytes(dir, m, "reserved-bbt.bin", &bbt_raw).map_err(DriveError::Fatal)?;
    }

    let dtb_path = dir.path().join("device.dtb");
    let blob = if dtb_path.is_file() {
        let blob = std::fs::read(&dtb_path).map_err(DriveError::fatal)?;
        if find_record(m, "device.dtb").is_none() {
            record(dir, m, "device.dtb", blob.len() as u64, None).map_err(DriveError::Fatal)?;
        }
        blob
    } else {
        progress(Progress::Step("читаю таблицу разделов".into()));
        let mut blob = None;
        let mut last = None;
        for slot in dtb_slots(env_text.as_deref()) {
            match dev.dtb(slot) {
                Ok(b) => {
                    log::info!("amlogic: таблица разделов из DTB {slot}");
                    blob = Some(b);
                    break;
                }
                Err(e) => last = Some((slot, e)),
            }
        }
        let blob = blob.ok_or_else(|| {
            DriveError::Window(format!("чтение DTB не удалось (окно?): {last:?}"))
        })?;
        bytes(dir, m, "device.dtb", &blob).map_err(DriveError::Fatal)?;
        blob
    };
    let resolved = checked_layout(&blob, &bbt, |name, bound| dev.partition_size(name, bound))
        .map_err(DriveError::device)?;
    let layout = Layout {
        partitions: resolved
            .iter()
            .map(|p| (p.name.clone(), p.off, p.physical_size))
            .collect(),
        reserved: nand::RESERVED
            .iter()
            .map(|(n, o, s)| (n.to_string(), *o, *s))
            .collect(),
        nand_size: nand::NAND_SIZE,
    };
    let records = layout.to_records();
    let reserved = reserved_records();
    if m.layout.is_empty() {
        bytes(
            dir,
            m,
            "partition_table.tsv",
            layout_tsv(&layout).as_bytes(),
        )
        .map_err(DriveError::Fatal)?;
        m.layout = records;
        m.nand_size = layout.nand_size;
        m.reserved = reserved;
        save_manifest(dir, m).map_err(DriveError::Fatal)?;
        progress(Progress::Step(format!(
            "таблица разделов: {} разделов (физические смещения по BBT)",
            layout.partitions.len()
        )));
    } else {
        if m.nand_size != layout.nand_size || m.layout != records || m.reserved != reserved {
            return Err(DriveError::fatal(anyhow::anyhow!(
                "разметка/BBT изменились между проходами захвата — сохраните каталог отдельно и снимите новый бэкап"
            )));
        }
        if find_record(m, "partition_table.tsv").is_none() {
            bytes(
                dir,
                m,
                "partition_table.tsv",
                layout_tsv(&layout).as_bytes(),
            )
            .map_err(DriveError::Fatal)?;
        }
    }

    // 3. The complete map has passed store size checks.
    for rp in &resolved {
        let base = image_file(&rp.name);
        let expected = u64::from(rp.logical_size);
        if let Some(r) = find_record(m, &base)
            && r.expected != expected
        {
            return Err(DriveError::fatal(anyhow::anyhow!(
                "раздел {}: ожидаемый размер в чекпоинте ({:#x}) не совпал с BBT ({expected:#x})",
                rp.name,
                r.expected
            )));
        }
        if expected < rp.physical_size as u64 {
            progress(Progress::Step(format!(
                "{}: логический размер {expected:#x}, физический {:#x} \
                 (бед-блоки исключены)",
                rp.name, rp.physical_size
            )));
        }
        capture_item(
            dev,
            dir,
            m,
            progress,
            Item {
                base: &base,
                label: &rp.name,
                expected,
                off: rp.off,
                physical: Some(rp.physical_size as u64),
                bbt: &bbt,
                phys_len: rp.physical_size,
            },
        )?;
    }

    // 4. Device-unique reserved areas have fixed physical boundaries.
    //    Capture their good pages only. The BBT was already saved above.
    for (name, off, size) in &layout.reserved {
        if name == "bbt" {
            continue;
        }
        let base = format!("reserved-{name}.bin");
        progress(Progress::Step(format!("зарезервированная область {name}")));
        capture_item(
            dev,
            dir,
            m,
            progress,
            Item {
                base: &base,
                label: &base,
                expected: u64::from(bbt.good_bytes_in(*off, *size).map_err(DriveError::fatal)?),
                off: *off,
                physical: None,
                bbt: &bbt,
                phys_len: *size,
            },
        )?;
    }
    let after = dev
        .bbt()
        .context("повторное чтение BBT")
        .map_err(DriveError::device)?;
    if after != bbt_raw {
        return Err(DriveError::fatal(anyhow::anyhow!(
            "BBT изменилась во время захвата"
        )));
    }
    Ok(())
}

fn load_verified_manifest(path: &Path) -> anyhow::Result<Manifest> {
    ensure!(
        std::fs::symlink_metadata(path)?.file_type().is_dir(),
        "захват — не каталог"
    );
    let mp = path.join("manifest.json");
    let meta = std::fs::symlink_metadata(&mp)?;
    ensure!(
        meta.file_type().is_file() && meta.len() <= 1024 * 1024,
        "некорректный файл манифеста"
    );
    let m: Manifest = serde_json::from_slice(&std::fs::read(mp)?)?;
    validate(path, &m)?;
    Ok(m)
}

/// Verify the recorded inventory, geometry, sizes and checksums on
/// disk — without touching USB. The layout from the manifest is
/// re-checked against the stored device.dtb.
pub fn verify(path: &Path) -> anyhow::Result<BackupReport> {
    let m = load_verified_manifest(path)?;
    Ok(BackupReport {
        path: path.into(),
        status: m.status,
    })
}

/// A checksum over a subset of files does not establish a complete backup.
/// Bind every catalog record to the inventory verified against DTB and BBT.
fn check_catalog(m: &Manifest, entry: &jb_core::backup_catalog::BackupEntry) -> anyhow::Result<()> {
    use jb_core::backup_catalog as catalog;
    let c = &entry.manifest;
    ensure!(
        c.model == jb_core::model::Model::CapsulaMiniAmlogic
            && entry.dir.file_name().and_then(|n| n.to_str()) == Some(&c.key)
            && (c.status == catalog::Status::Complete) == (m.status == Status::Complete)
            && c.images.len() + c.extras.len() == m.files.len(),
        "backup.json не соответствует манифесту захвата"
    );
    for f in &m.files {
        let matches = if let Some(name) = partition_of_image(f.name.trim_end_matches(".partial")) {
            c.images.iter().any(|img| {
                img.partition == name
                    && img.file == f.name
                    && img.complete == (f.expected == f.actual)
                    && img.size == f.actual
                    && img.sha256 == f.sha256
            })
        } else {
            c.extras.iter().any(|x| {
                x.file == f.name
                    && x.size == f.actual
                    && x.sha256 == f.sha256
                    && x.role == v2_role(&f.name)
            })
        };
        ensure!(
            matches,
            "запись {} в backup.json не совпадает с manifest.json",
            f.name
        );
    }
    Ok(())
}

/// Run the same inventory, geometry and identity checks as a restore,
/// without accessing a USB device.
pub fn verify_catalog_entry(entry: &jb_core::backup_catalog::BackupEntry) -> anyhow::Result<()> {
    verify_restore(entry, &entry.manifest.key).map(|_| ())
}

pub(crate) fn verify_restore(
    entry: &jb_core::backup_catalog::BackupEntry,
    id: &str,
) -> anyhow::Result<BadBlockTable> {
    let path = &entry.dir;
    let m = load_verified_manifest(path)?;
    check_catalog(&m, entry)?;
    ensure!(
        entry.manifest.key == id && device_id(&std::fs::read(path.join("env-export.bin"))?)? == id,
        "захват принадлежит другой колонке"
    );
    Ok(BadBlockTable::parse_rsv(&std::fs::read(
        path.join("reserved-bbt.bin"),
    )?)?)
}

fn validate(path: &Path, m: &Manifest) -> anyhow::Result<()> {
    ensure!(
        matches!(m.schema, 2 | SCHEMA)
            && m.profile == PROFILE
            && m.nand_size > 0
            && m.page_size == nand::PAGE_SIZE
            && m.oob_size == nand::OOB_SIZE
            && m.device_read_passes == 1,
        "неподдерживаемая геометрия/схема захвата"
    );
    ensure!(
        matches!(m.status, Status::Complete | Status::Warnings) && m.error.is_none(),
        "захват не завершился"
    );
    ensure!(!m.layout.is_empty(), "в захвате нет разметки");
    let dtb_path = path.join("device.dtb");
    ensure!(dtb_path.is_file(), "в захвате нет device.dtb");
    let blob = std::fs::read(&dtb_path)?;
    let bbt_path = path.join("reserved-bbt.bin");

    let (layout, logical_by_name): (Layout, Option<std::collections::BTreeMap<String, u64>>) =
        match m.schema {
            SCHEMA => {
                ensure!(
                    m.nand_size == nand::NAND_SIZE,
                    "размер NAND в схеме 3 не совпадает с A113X ({:#x})",
                    m.nand_size
                );
                let raw_bbt = std::fs::read(&bbt_path)
                    .with_context(|| "в захвате схемы 3 нет reserved-bbt.bin".to_string())?;
                let bbt = BadBlockTable::parse_rsv(&raw_bbt)
                    .context("reserved-bbt.bin захвата не разбирается")?;
                let resolved = checked_layout(&blob, &bbt, |name, _| {
                    let rec =
                        find_record(m, &image_file(name)).context("нет раздела в манифесте")?;
                    Ok(usize::try_from(rec.expected)?)
                })?;
                let layout = Layout {
                    partitions: resolved
                        .iter()
                        .map(|p| (p.name.clone(), p.off, p.physical_size))
                        .collect(),
                    reserved: nand::RESERVED
                        .iter()
                        .map(|(n, o, s)| (n.to_string(), *o, *s))
                        .collect(),
                    nand_size: nand::NAND_SIZE,
                };
                ensure!(
                    layout.to_records() == m.layout,
                    "разметка манифеста отличается от физической разметки по device.dtb и BBT"
                );
                ensure!(
                    m.reserved == reserved_records(),
                    "reserved-области манифеста отличаются от карты платформы"
                );
                let logical = resolved
                    .into_iter()
                    .map(|p| (p.name, p.logical_size as u64))
                    .collect();
                (layout, Some(logical))
            }
            2 => {
                ensure!(
                    m.layout.len() >= 2,
                    "в legacy-захвате схемы 2 нет bootloader/tpl"
                );
                ensure!(
                    m.reserved == reserved_records(),
                    "reserved-области не совпали с картой платформы"
                );
                let tpl_start = m.layout[1].off;
                let derived = layout_from_dtb(&blob, tpl_start, m.nand_size)?;
                ensure_platform(&derived)?;
                let records: Vec<PartitionRecord> = derived
                    .iter()
                    .map(|(name, off, size)| PartitionRecord {
                        name: name.clone(),
                        off: *off,
                        physical_size: *size,
                    })
                    .collect();
                ensure!(
                    records == m.layout,
                    "разметка манифеста отличается от разметки в device.dtb"
                );
                let raw_bbt = std::fs::read(&bbt_path).ok();
                let clean_bbt = raw_bbt
                    .as_deref()
                    .and_then(|raw| BadBlockTable::parse_rsv(raw).ok())
                    .filter(|bbt| !bbt.has_any_bad_blocks());
                if clean_bbt.is_none() {
                    bail!(
                        "захват старой схемы 2 несовместим: в reserved-bbt.bin есть \
                         бед-блоки или BBT не читается — смещения разделов в нём не \
                         сдвинуты с учётом бед-блоков (разделы могут перекрываться). \
                         Переместите каталог {} и снимите новый бэкап",
                        path.display()
                    );
                }
                let layout = Layout::from_records(&m.layout, &m.reserved, m.nand_size);
                (layout, None)
            }
            _ => unreachable!("schema checked above"),
        };

    struct ExpectedFile {
        limit: u64,
        can_short: bool,
        exact: Option<u64>,
        physical: Option<u64>,
        env_text: bool,
        tsv: bool,
    }
    let plain = |limit: u64, exact: Option<u64>| ExpectedFile {
        limit,
        can_short: false,
        exact,
        physical: None,
        env_text: false,
        tsv: false,
    };
    let mut expected = std::collections::BTreeMap::new();
    expected.insert(
        "env-export.bin".into(),
        plain(amlogic::ENV_SIZE as u64, Some(amlogic::ENV_SIZE as u64)),
    );
    // The text export and the tsv are produced locally and are
    // bounded by the binary environment / the layout.
    expected.insert(
        "env.txt".into(),
        ExpectedFile {
            limit: amlogic::ENV_SIZE as u64,
            can_short: false,
            exact: None,
            physical: None,
            env_text: true,
            tsv: false,
        },
    );
    expected.insert(
        "partition_table.tsv".into(),
        ExpectedFile {
            limit: 64 * 1024,
            can_short: false,
            exact: None,
            physical: None,
            env_text: false,
            tsv: true,
        },
    );
    expected.insert(
        "device.dtb".into(),
        plain(blob.len() as u64, Some(blob.len() as u64)),
    );
    for (name, _, size) in &layout.partitions {
        let physical = *size as u64;
        let (limit, exact) = if let Some(logical) = &logical_by_name {
            let logical = *logical
                .get(name)
                .with_context(|| format!("в разметке нет раздела {name}"))?;
            (logical, Some(logical))
        } else {
            // Legacy schema 2 has no bad blocks (checked above), so the
            // logical capacity equals the nominal physical size; the
            // recorded expected size must match it exactly.
            (physical, Some(physical))
        };
        expected.insert(
            image_file(name),
            ExpectedFile {
                limit,
                can_short: true,
                exact,
                physical: Some(physical),
                env_text: false,
                tsv: false,
            },
        );
    }
    let table = BadBlockTable::parse_rsv(&std::fs::read(&bbt_path)?)?;
    for (name, off, size) in &layout.reserved {
        let bytes = u64::from(table.good_bytes_in(*off, *size)?);
        ensure!(
            bytes != 0 && (name != "bbt" || bytes == u64::from(*size)),
            "нечитаемая reserved-область {name}"
        );
        expected.insert(format!("reserved-{name}.bin"), plain(bytes, Some(bytes)));
    }

    let mut short = false;
    for file in &m.files {
        safe_capture_name(&file.name)?;
        let name = file.name.strip_suffix(".partial").unwrap_or(&file.name);
        let exp = expected
            .remove(name)
            .context("неожиданный/дублирующийся файл захвата")?;
        if exp.env_text {
            ensure!(
                file.expected < amlogic::ENV_SIZE as u64,
                "переполнен текст окружения"
            );
        } else if exp.tsv {
            ensure!(file.expected < 64 * 1024, "переполнена таблица разделов");
        } else if let Some(exact) = exp.exact {
            ensure!(file.expected == exact, "неожиданный размер {name}");
        }
        if let Some(physical) = exp.physical {
            ensure!(
                exp.can_short && file.physical_size == Some(physical),
                "некорректный физический размер {name}"
            );
            ensure!(
                file.expected > 0 && file.expected <= exp.limit,
                "некорректный логический размер {name}"
            );
        } else {
            ensure!(
                file.physical_size.is_none(),
                "физический размер у не-раздела {name}"
            );
        }
        let partial = file.actual < file.expected;
        ensure!(
            file.actual <= file.expected && (!partial || exp.can_short),
            "некорректный размер захвата {name}"
        );
        ensure!(
            file.name.ends_with(".partial") == partial,
            "некорректный статус частичного файла"
        );
        short |= partial;
        let p = path.join(&file.name);
        let meta = std::fs::symlink_metadata(&p)?;
        ensure!(
            meta.file_type().is_file() && meta.len() == file.actual,
            "некорректный файл захвата {}",
            file.name
        );
        ensure!(
            file_sha256(&p)? == file.sha256,
            "контрольная сумма {} не сошлась",
            file.name
        );
    }
    ensure!(expected.is_empty(), "в захвате нет части файлов инвентаря");
    if m.schema == SCHEMA {
        ensure!(
            std::fs::read(path.join("partition_table.tsv"))? == layout_tsv(&layout).as_bytes(),
            "partition_table.tsv отличается от проверенной разметки"
        );
    }
    let env = std::fs::read(path.join("env-export.bin"))?;
    let text = environment_text(&env)?;
    ensure!(
        std::fs::read(path.join("env.txt"))? == text.as_bytes(),
        "текст окружения отличается от сырого экспорта"
    );
    ensure!(
        (m.status == Status::Warnings) == short,
        "несогласованный статус завершения"
    );
    Ok(())
}

fn save_manifest(dir: &CaptureDirectory, m: &Manifest) -> anyhow::Result<()> {
    dir.replace_file("manifest.json", &serde_json::to_vec_pretty(m)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use amlogic::bbt::{BBT_RSV_LEN, BLOCK_COUNT, BLOCK_FACTORY_BAD};
    use std::cell::RefCell;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    fn tmpdir(tag: &str) -> PathBuf {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!(
            "jb-amlogic-capture-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn env_bytes(text: &str) -> Vec<u8> {
        let mut data = vec![0u8; amlogic::ENV_SIZE];
        data[..text.len()].copy_from_slice(text.as_bytes());
        data
    }

    fn test_env(id: &str) -> Vec<u8> {
        env_bytes(&format!("bootcmd=run storeboot\ndeviceid={id}\n"))
    }

    fn bbt_raw_with(entries: &[(u32, u8)]) -> Vec<u8> {
        let mut table = vec![0u8; BLOCK_COUNT];
        for &(peb, status) in entries {
            table[peb as usize] = status;
        }
        let mut raw = vec![0xFFu8; BBT_RSV_LEN as usize];
        raw[..BLOCK_COUNT].copy_from_slice(&table);
        raw
    }

    const SIX_BAD: &[(u32, u8)] = &[
        (290, BLOCK_FACTORY_BAD),
        (1373, BLOCK_FACTORY_BAD),
        (1536, BLOCK_FACTORY_BAD),
        (1537, BLOCK_FACTORY_BAD),
        (1850, BLOCK_FACTORY_BAD),
        (1912, BLOCK_FACTORY_BAD),
    ];

    /// FDT builder for the real Mini map and the small synthetic DTBs.
    struct MiniBuilder {
        strings: Vec<u8>,
        st: Vec<u8>,
    }
    impl MiniBuilder {
        fn new() -> Self {
            MiniBuilder {
                strings: vec![],
                st: vec![],
            }
        }
        fn u32(&mut self, v: u32) {
            self.st.extend_from_slice(&v.to_be_bytes());
        }
        fn stroff(&mut self, s: &str) -> u32 {
            let off = self.strings.len() as u32;
            self.strings.extend_from_slice(s.as_bytes());
            self.strings.push(0);
            off
        }
        fn prop(&mut self, name: &str, value: &[u8]) {
            let off = self.stroff(name);
            self.u32(3);
            self.u32(value.len() as u32);
            self.u32(off);
            self.st.extend_from_slice(value);
            while !self.st.len().is_multiple_of(4) {
                self.st.push(0);
            }
        }
        fn begin(&mut self, name: &str) {
            self.u32(1);
            self.st.extend_from_slice(name.as_bytes());
            self.st.push(0);
            while !self.st.len().is_multiple_of(4) {
                self.st.push(0);
            }
        }
        fn end(&mut self) {
            self.u32(2);
        }
        fn build(mut self) -> Vec<u8> {
            self.u32(9);
            let header = 40usize;
            let struct_off = header + 16;
            let total = struct_off + self.st.len() + self.strings.len();
            let mut b = vec![0u8; total];
            let put =
                |b: &mut Vec<u8>, n: usize, v: u32| b[n..n + 4].copy_from_slice(&v.to_be_bytes());
            put(&mut b, 0, 0xd00d_feed);
            put(&mut b, 4, total as u32);
            put(&mut b, 8, struct_off as u32);
            put(&mut b, 12, (struct_off + self.st.len()) as u32);
            put(&mut b, 16, header as u32);
            put(&mut b, 20, 17);
            put(&mut b, 24, 16);
            put(&mut b, 32, self.strings.len() as u32);
            put(&mut b, 36, self.st.len() as u32);
            b[struct_off..struct_off + self.st.len()].copy_from_slice(&self.st);
            b[struct_off + self.st.len()..].copy_from_slice(&self.strings);
            b
        }
    }

    fn mini_dtb() -> Vec<u8> {
        let sizes: [u32; 7] = [
            0, 0x20_0000, 0x100_0000, 0x100_0000, 0x400_0000, 0x400_0000, 0,
        ];
        let mut b = MiniBuilder::new();
        b.begin("");
        b.prop("compatible", b"amlogic,meson-axg");
        b.begin("nand-controller@7800");
        b.prop("compatible", b"amlogic,aml_mtd_nand");
        b.prop("fip_size", &FIP_SIZE.to_be_bytes());
        b.begin("nand_partition");
        for (name, size) in NORMAL_PARTITIONS.iter().zip(sizes) {
            b.begin(name);
            b.prop("size", &size.to_be_bytes());
            b.end();
        }
        b.end();
        b.end();
        b.end();
        b.build()
    }

    struct Fake {
        calls: RefCell<Vec<String>>,
        bbt_raw: Vec<u8>,
        blob: Vec<u8>,
        fail: bool,
        environment: Option<Vec<u8>>,
        /// Maximum bytes returned by one read call (simulates a window
        /// ending in the middle of a read).
        chunk: usize,
        size_override: Option<(String, usize)>,
    }
    impl Fake {
        fn new(bbt_raw: Vec<u8>) -> Self {
            Fake {
                calls: RefCell::new(Vec::new()),
                bbt_raw,
                blob: mini_dtb(),
                fail: false,
                environment: None,
                chunk: usize::MAX,
                size_override: None,
            }
        }
        fn resolved(&self) -> Vec<bbt::ResolvedPartition> {
            let bbt = BadBlockTable::parse_rsv(&self.bbt_raw).unwrap();
            resolve_device_layout(&self.blob, &bbt).unwrap()
        }
    }
    impl Device for Fake {
        fn partition_size(&mut self, name: &str, max_physical: u32) -> anyhow::Result<usize> {
            self.calls
                .borrow_mut()
                .push(format!("size:{name}:{max_physical:#x}"));
            if let Some((n, v)) = &self.size_override
                && n == name
            {
                return Ok(*v);
            }
            let resolved = self.resolved();
            let p = resolved
                .iter()
                .find(|p| p.name == name)
                .with_context(|| format!("unknown partition {name}"))?;
            Ok(p.logical_size as usize)
        }
        fn env(&mut self) -> anyhow::Result<Vec<u8>> {
            self.calls.borrow_mut().push("env".into());
            Ok(self
                .environment
                .clone()
                .unwrap_or_else(|| test_env("0306629AC6F0EF55")))
        }
        fn bbt(&mut self) -> anyhow::Result<Vec<u8>> {
            self.calls.borrow_mut().push("bbt".into());
            Ok(self.bbt_raw.clone())
        }
        fn dtb(&mut self, slot: &str) -> anyhow::Result<Vec<u8>> {
            self.calls.borrow_mut().push(format!("dtb:{slot}"));
            Ok(self.blob.clone())
        }
        #[allow(clippy::too_many_arguments)]
        fn read_partition(
            &mut self,
            _bbt: &BadBlockTable,
            part_off: u32,
            part_phys_len: u32,
            logical_start: u32,
            logical_len: u32,
            out: &mut dyn Write,
            _: &dyn Fn(usize),
        ) -> anyhow::Result<usize> {
            self.calls.borrow_mut().push(format!(
                "part:{part_off:#x}:{part_phys_len:#x}:{logical_start:#x}:{logical_len:#x}"
            ));
            anyhow::ensure!(!self.fail, "device rejected the command: failed:");
            let n = (logical_len as usize).min(self.chunk);
            write_zeros(out, n)?;
            Ok(n)
        }
    }

    fn write_zeros(out: &mut dyn Write, mut n: usize) -> anyhow::Result<()> {
        let buf = [0u8; 64 * 1024];
        while n > 0 {
            let k = n.min(buf.len());
            out.write_all(&buf[..k])?;
            n -= k;
        }
        Ok(())
    }

    fn run_pass(dev: &mut impl Device, dir_path: &Path) -> anyhow::Result<Pass> {
        let dir = CaptureDirectory::open(dir_path)?;
        let mut m: Manifest =
            serde_json::from_slice(&std::fs::read(dir_path.join("manifest.json"))?)?;
        ensure!(m.status == Status::Running, "захват уже завершён");
        match drive(dev, &dir, &mut m, &|_| {}) {
            Ok(()) => {
                m.status = if m.files.iter().any(|f| f.actual != f.expected) {
                    Status::Warnings
                } else {
                    Status::Complete
                };
                validate(dir_path, &m)?;
                let sums = m
                    .files
                    .iter()
                    .map(|f| format!("{}  {}\n", f.sha256, f.name))
                    .collect::<String>();
                dir.write_file("SHA256SUMS.txt", sums.as_bytes())?;
                save_manifest(&dir, &m)?;
                Ok(Pass::Done(BackupReport {
                    path: dir.path().into(),
                    status: m.status,
                }))
            }
            Err(DriveError::Window(reason)) => {
                save_manifest(&dir, &m)?;
                Ok(Pass::Interrupted(reason))
            }
            Err(DriveError::Fatal(error)) => {
                m.status = Status::Failed;
                m.error = Some(format!("{error:#}"));
                save_manifest(&dir, &m)?;
                Err(error)
            }
        }
    }

    #[test]
    fn incomplete_capture_resumes_or_preserves_failed_attempt_before_retry() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let id = "0306629AC6F0EF55";
        let env = test_env(id);
        let OpenedCapture::Run(dir) = open_or_start(parent, &env).unwrap() else {
            panic!("new capture expected");
        };
        let mut dev = Fake::new(bbt_raw_with(SIX_BAD));
        dev.chunk = 4096;
        assert!(matches!(
            run_pass(&mut dev, &dir).unwrap(),
            Pass::Interrupted(_)
        ));
        assert!(matches!(
            peek_backup_state(parent, id),
            BackupState::Incomplete { resumable: true }
        ));
        let partial = format!("{}.partial", image_file("bootloader"));
        assert!(matches!(open_or_start(parent, &env).unwrap(), OpenedCapture::Run(p) if p == dir));
        assert_eq!(std::fs::metadata(dir.join(&partial)).unwrap().len(), 4096);

        dev.fail = true;
        let err = run_pass(&mut dev, &dir).unwrap_err();
        assert!(
            err.to_string().contains("bootloader: чтение прервано"),
            "{err:#}"
        );
        assert!(matches!(
            peek_backup_state(parent, id),
            BackupState::Incomplete { resumable: false }
        ));
        assert!(!dir.join("backup.json").exists());
        assert!(verify(&dir).is_err());
        let failed = std::fs::read(dir.join("manifest.json")).unwrap();
        assert!(matches!(open_or_start(parent, &env).unwrap(), OpenedCapture::Run(p) if p == dir));
        assert!(!dir.join(&partial).exists());
        assert_eq!(
            peek_status(parent, id),
            Some((dir.clone(), Status::Running))
        );
        let saved = std::fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p != &dir)
            .unwrap()
            .join(id);
        assert_eq!(std::fs::read(saved.join("manifest.json")).unwrap(), failed);
        assert_eq!(std::fs::metadata(saved.join(partial)).unwrap().len(), 4096);
    }

    #[test]
    fn incomplete_capture_never_moves_a_conflicting_published_backup() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let id = "0306629AC6F0EF55";
        let env = test_env(id);
        let OpenedCapture::Run(dir) = open_or_start(parent, &env).unwrap() else {
            panic!("new capture expected");
        };
        let mut dev = Fake::new(bbt_raw_with(SIX_BAD));
        dev.fail = true;
        run_pass(&mut dev, &dir).unwrap_err();
        std::fs::write(dir.join("backup.json"), b"reserved").unwrap();
        assert!(open_or_start(parent, &env).is_err());
        assert_eq!(std::fs::read(dir.join("backup.json")).unwrap(), b"reserved");
        assert_eq!(peek_status(parent, id), Some((dir, Status::Failed)));
    }

    #[test]
    fn schema3_capture_with_bad_blocks_verifies_with_shifted_layout() {
        let parent = tmpdir("full");
        let env_raw = test_env("0306629AC6F0EF55");
        let dir = match open_or_start(&parent, &env_raw).unwrap() {
            OpenedCapture::Run(p) => p,
            OpenedCapture::Done(_) => panic!("новый каталог не Run"),
        };
        let mut dev = Fake::new(bbt_raw_with(SIX_BAD));
        let report = match run_pass(&mut dev, &dir).unwrap() {
            Pass::Done(r) => r,
            Pass::Interrupted(r) => panic!("захват прервался: {r}"),
        };
        assert_eq!(report.status, Status::Complete);
        let m: Manifest =
            serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m.schema, 3);
        let rec = |name: &str| m.layout.iter().find(|r| r.name == name).unwrap();
        assert_eq!(
            (rec("boot_b").off, rec("boot_b").physical_size),
            (0x0220_0000, 0x0102_0000)
        );
        assert_eq!(
            (rec("system_a").off, rec("system_a").physical_size),
            (0x0322_0000, 0x0400_0000)
        );
        assert_eq!(
            (rec("system_b").off, rec("system_b").physical_size),
            (0x0722_0000, 0x0402_0000)
        );
        assert_eq!(
            (rec("data").off, rec("data").physical_size),
            (0x0b24_0000, 0x04dc_0000)
        );
        let data_file = m.files.iter().find(|f| f.name == "08_data.img").unwrap();
        assert_eq!(data_file.expected, 81_002_496);
        assert_eq!(data_file.actual, 81_002_496);
        assert_eq!(data_file.physical_size, Some(0x04dc_0000));
        assert!(m.files.iter().all(|f| f.actual == f.expected));
        let calls = dev.calls.borrow().clone();
        assert!(calls.contains(&"bbt".to_string()));
        assert!(calls.iter().any(|c| c == "dtb:boot_a"));
        // Every normal partition's store size was checked against BBT.
        for name in NORMAL_PARTITIONS {
            assert!(
                calls
                    .iter()
                    .any(|c| c.starts_with(&format!("size:{name}:"))),
                "no store size check for {name}: {calls:?}"
            );
        }
        // verify re-derives the physical layout/BBT and checks all sums.
        let verified = verify(&report.path).unwrap();
        assert_eq!(verified.status, Status::Complete);
        let id = device_id(&env_raw).unwrap();
        assert!(matches!(peek_backup_state(&parent, &id), BackupState::None));
        let mut entry = publish_v2_after_verify(&dir, &m).unwrap().unwrap();
        assert!(
            matches!(peek_backup_state(&parent, &id), BackupState::Verified { dir: p } if p == dir)
        );
        check_catalog(&m, &entry).unwrap();
        let image = entry.manifest.images.pop().unwrap();
        assert!(check_catalog(&m, &entry).is_err());
        entry.manifest.images.push(image);
        entry.manifest.images[0].complete = false;
        assert!(check_catalog(&m, &entry).is_err());
        entry.manifest.images[0].complete = true;
        entry.manifest.key = "other".into();
        assert!(check_catalog(&m, &entry).is_err());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn schema3_resume_truncates_partial_pages_before_reading() {
        let parent = tmpdir("trunc");
        let dir = CaptureDirectory::create(&parent, "trunc").unwrap();
        let mut m = fresh_manifest();
        // main (non-raw): 2500 bytes -> truncate to one 2048-byte page,
        // then read the remaining two pages from off+2048.
        let partial = "reserved-main.bin.partial";
        let mut f = dir.create_file(partial).unwrap();
        f.write_all(&vec![0xAAu8; 2500]).unwrap();
        f.sync_all().unwrap();
        drop(f);
        record(
            &dir,
            &mut m,
            "reserved-main.bin",
            3 * nand::PAGE_SIZE as u64,
            None,
        )
        .unwrap();
        let mut dev = Fake::new(bbt_raw_with(&[]));
        let off = 0x30_0000;
        capture_item(
            &mut dev,
            &dir,
            &mut m,
            &|_| {},
            Item {
                base: "reserved-main.bin",
                label: "main",
                expected: 3 * nand::PAGE_SIZE as u64,
                off,
                physical: None,
                bbt: &BadBlockTable::empty(),
                phys_len: bbt::PEB_SIZE,
            },
        )
        .unwrap();
        assert_eq!(
            *dev.calls.borrow(),
            vec![format!(
                "part:{off:#x}:{:#x}:{:#x}:{:#x}",
                bbt::PEB_SIZE,
                nand::PAGE_SIZE,
                2 * nand::PAGE_SIZE
            )]
        );
        let data = std::fs::read(dir.path().join("reserved-main.bin")).unwrap();
        assert_eq!(data.len(), 3 * nand::PAGE_SIZE as usize);
        assert!(data[..nand::PAGE_SIZE as usize].iter().all(|&b| b == 0xAA));
        assert!(data[nand::PAGE_SIZE as usize..].iter().all(|&b| b == 0));

        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn rejects_damaged_prefix_or_published_checkpoint_before_reading() {
        for (initial, changed) in [(2048, 2048), (4096, 4096), (2048, 4097), (2048, 1024)] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = CaptureDirectory::create(tmp.path(), "resume").unwrap();
            let mut m = fresh_manifest();
            let base = "test.img";
            dir.write_file("test.img.partial", &vec![1; initial])
                .unwrap();
            record(&dir, &mut m, base, 4096, None).unwrap();
            let path = dir.path().join(&m.files[0].name);
            std::fs::write(&path, vec![2; changed]).unwrap();
            let mut dev = Fake::new(bbt_raw_with(&[]));
            let res = capture_item(
                &mut dev,
                &dir,
                &mut m,
                &|_| {},
                Item {
                    base,
                    label: base,
                    expected: 4096,
                    off: 0,
                    physical: None,
                    bbt: &BadBlockTable::empty(),
                    phys_len: bbt::PEB_SIZE,
                },
            );
            assert!(matches!(res, Err(DriveError::Fatal(_))));
            assert!(dev.calls.borrow().is_empty());
        }
    }

    #[test]
    fn runtime_bad_policy_must_match_every_partition_size() {
        let bbt = BadBlockTable::parse_rsv(&bbt_raw_with(&[(219, 1), (1536, 2)])).unwrap();
        let blob = mini_dtb();
        for grown in [false, true] {
            let layout = checked_layout(&blob, &bbt, |name, _| {
                let size = amlogic::partition(name).unwrap().2 / bbt::PEB_SIZE;
                let usable = match name {
                    "data" => size - 1 - u32::from(grown),
                    "boot_a" if !grown => size - 1,
                    _ => size,
                };
                Ok((usable * bbt::PEB_SIZE) as usize)
            })
            .unwrap();
            assert_eq!(
                layout.last().unwrap().off,
                (1424 + u32::from(grown)) * bbt::PEB_SIZE
            );
        }
        // Compensated boot_a combined with an unshifted data cannot be a map.
        assert!(
            checked_layout(&blob, &bbt, |name, _| {
                let size = amlogic::partition(name).unwrap().2;
                Ok((size - u32::from(name == "data") * bbt::PEB_SIZE) as usize)
            })
            .is_err()
        );
    }

    #[test]
    fn schema3_store_size_mismatch_is_fatal_and_never_retried_as_window() {
        let parent = tmpdir("mismatch");
        let env_raw = test_env("0306629AC6F0EF55");
        let dir = match open_or_start(&parent, &env_raw).unwrap() {
            OpenedCapture::Run(p) => p,
            OpenedCapture::Done(_) => panic!("новый каталог не Run"),
        };
        let mut dev = Fake::new(bbt_raw_with(SIX_BAD));
        let tpl = dev
            .resolved()
            .into_iter()
            .find(|p| p.name == "tpl")
            .unwrap();
        dev.size_override = Some((
            "tpl".into(),
            tpl.logical_size as usize - nand::PAGE_SIZE as usize,
        ));
        let err = run_pass(&mut dev, &dir).expect_err("mismatch must be fatal");
        assert!(err.to_string().contains("store size"), "{err}");
        assert!(err.to_string().contains("tpl"), "{err}");
        let m: Manifest =
            serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m.status, Status::Failed);
        let calls = dev.calls.borrow().clone();
        assert!(calls.iter().any(|c| c.starts_with("size:tpl:")));
        assert!(!calls.iter().any(|c| c.starts_with("size:misc:")));
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn schema3_bbt_change_across_reconnect_is_fatal() {
        let parent = tmpdir("bbtchange");
        let env_raw = test_env("0306629AC6F0EF55");
        let dir = match open_or_start(&parent, &env_raw).unwrap() {
            OpenedCapture::Run(p) => p,
            OpenedCapture::Done(_) => panic!("новый каталог не Run"),
        };
        // First window: stop after 1024 bytes of bootloader.
        let mut dev = Fake::new(bbt_raw_with(SIX_BAD));
        dev.chunk = 1024;
        match run_pass(&mut dev, &dir).unwrap() {
            Pass::Interrupted(_) => {}
            Pass::Done(_) => panic!("короткое чтение не прервало проход"),
        }
        assert!(dir.join("reserved-bbt.bin").is_file());
        assert!(dir.join("device.dtb").is_file());
        // Second window: the BBT changed (a new factory bad block).
        let mut changed = SIX_BAD.to_vec();
        changed.push((400, BLOCK_FACTORY_BAD));
        let mut dev = Fake::new(bbt_raw_with(&changed));
        let err = run_pass(&mut dev, &dir).expect_err("changed BBT must be fatal");
        assert!(err.to_string().contains("BBT изменился"), "{err}");
        assert_eq!(
            *dev.calls.borrow(),
            vec!["env".to_string(), "bbt".to_string()]
        );
        let m: Manifest =
            serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m.status, Status::Failed);
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn schema3_reconnect_with_another_deviceid_is_fatal() {
        let parent = tmpdir("devchange");
        let env_raw = test_env("0306629AC6F0EF55");
        let dir = match open_or_start(&parent, &env_raw).unwrap() {
            OpenedCapture::Run(p) => p,
            OpenedCapture::Done(_) => panic!("новый каталог не Run"),
        };
        let mut dev = Fake::new(bbt_raw_with(SIX_BAD));
        dev.chunk = 1024;
        match run_pass(&mut dev, &dir).unwrap() {
            Pass::Interrupted(_) => {}
            Pass::Done(_) => panic!("короткое чтение не прервало проход"),
        }
        let mut dev = Fake::new(bbt_raw_with(SIX_BAD));
        dev.environment = Some(test_env("FFFFFFFFFFFFFFFF"));
        let err = run_pass(&mut dev, &dir).expect_err("another board must be fatal");
        assert!(err.to_string().contains("другая колонка"), "{err}");
        assert_eq!(*dev.calls.borrow(), vec!["env".to_string()]);
        let m: Manifest =
            serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m.status, Status::Failed);
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn empty_partial_without_manifest_record_resumes_without_create_new_failure() {
        let parent = tmpdir("emptypartial");
        let dir = CaptureDirectory::create(&parent, "emptypartial").unwrap();
        let mut m = fresh_manifest();
        // Simulate a crash after create_file(".partial") and before record().
        dir.create_file("reserved-empty.bin.partial").unwrap();
        let mut dev = Fake::new(bbt_raw_with(&[]));
        let off = 0x30_0000;
        capture_item(
            &mut dev,
            &dir,
            &mut m,
            &|_| {},
            Item {
                base: "reserved-empty.bin",
                label: "empty",
                expected: nand::PAGE_SIZE as u64,
                off,
                physical: None,
                bbt: &BadBlockTable::empty(),
                phys_len: bbt::PEB_SIZE,
            },
        )
        .unwrap();
        assert_eq!(
            *dev.calls.borrow(),
            vec![format!(
                "part:{off:#x}:{:#x}:0x0:{:#x}",
                bbt::PEB_SIZE,
                nand::PAGE_SIZE
            )]
        );
        let data = std::fs::read(dir.path().join("reserved-empty.bin")).unwrap();
        assert_eq!(data.len(), nand::PAGE_SIZE as usize);
        std::fs::remove_dir_all(&parent).unwrap();
    }

    fn add_file(
        dir: &Path,
        files: &mut Vec<FileRecord>,
        name: &str,
        data: &[u8],
        physical: Option<u64>,
    ) {
        std::fs::write(dir.join(name), data).unwrap();
        files.push(FileRecord {
            name: name.to_string(),
            expected: data.len() as u64,
            physical_size: physical,
            actual: data.len() as u64,
            sha256: file_sha256(&dir.join(name)).unwrap(),
        });
    }

    fn add_sparse_file(
        dir: &Path,
        files: &mut Vec<FileRecord>,
        name: &str,
        len: u64,
        physical: Option<u64>,
    ) {
        let f = std::fs::File::create(dir.join(name)).unwrap();
        f.set_len(len).unwrap();
        f.sync_all().unwrap();
        drop(f);
        files.push(FileRecord {
            name: name.to_string(),
            expected: len,
            physical_size: physical,
            actual: len,
            sha256: file_sha256(&dir.join(name)).unwrap(),
        });
    }

    /// Build a legacy (schema 2) capture directory with nominal layout
    /// and the given BBT entries. With `full_size` the partition images
    /// are sparse files of the exact nominal physical capacity; otherwise
    /// they are 2048-byte stubs (negative fixture).
    fn legacy_capture(
        parent: &Path,
        entries: &[(u32, u8)],
        id: &str,
        full_size: bool,
    ) -> (PathBuf, Vec<u8>) {
        let env_raw = test_env(id);
        let dir = parent.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let blob = mini_dtb();
        let nominal = layout_from_dtb(&blob, PLATFORM_TPL_START, nand::NAND_SIZE).unwrap();
        let layout: Vec<PartitionRecord> = nominal
            .iter()
            .map(|(name, off, size)| PartitionRecord {
                name: name.clone(),
                off: *off,
                physical_size: *size,
            })
            .collect();
        let text = environment_text(&env_raw).unwrap().to_string();
        let mut files = Vec::new();
        add_file(&dir, &mut files, "env-export.bin", &env_raw, None);
        add_file(&dir, &mut files, "env.txt", text.as_bytes(), None);
        add_file(&dir, &mut files, "device.dtb", &blob, None);
        add_file(
            &dir,
            &mut files,
            "partition_table.tsv",
            b"1\tbootloader\t0\t4096\n",
            None,
        );
        for rec in &layout {
            let name = image_file(&rec.name);
            if full_size {
                add_sparse_file(
                    &dir,
                    &mut files,
                    &name,
                    rec.physical_size as u64,
                    Some(rec.physical_size as u64),
                );
            } else {
                add_file(
                    &dir,
                    &mut files,
                    &name,
                    &vec![0x5Au8; 2048],
                    Some(rec.physical_size as u64),
                );
            }
        }
        for rec in reserved_records() {
            let name = format!("reserved-{}.bin", rec.name);
            let data = if rec.name == "bbt" {
                bbt_raw_with(entries)
            } else {
                vec![0u8; rec.physical_size as usize]
            };
            add_file(&dir, &mut files, &name, &data, None);
        }
        let manifest = Manifest {
            schema: 2,
            profile: PROFILE.into(),
            nand_size: nand::NAND_SIZE,
            page_size: nand::PAGE_SIZE,
            oob_size: nand::OOB_SIZE,
            device_read_passes: 1,
            layout,
            reserved: reserved_records(),
            status: Status::Complete,
            files,
            error: None,
        };
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        (dir, env_raw)
    }

    #[test]
    fn legacy_schema2_with_bad_blocks_is_rejected_with_a_clear_message() {
        let parent = tmpdir("legacybad");
        let (dir, _) = legacy_capture(&parent, SIX_BAD, "AABBCCDDEEFF0011", false);
        let err = verify(&dir).expect_err("legacy bad-block capture must not verify");
        let msg = err.to_string();
        assert!(msg.contains("схемы 2"), "{msg}");
        assert!(msg.contains("бед-блоки"), "{msg}");
        assert!(msg.contains("Переместите каталог"), "{msg}");
        // publish_v2 must verify manifest.json and never publish it.
        assert!(publish_v2(&dir).is_err());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn legacy_schema2_short_images_are_rejected() {
        let parent = tmpdir("legacyshort");
        let (dir, _) = legacy_capture(&parent, &[], "AABBCCDDEEFF0011", false);
        let err = verify(&dir).expect_err("short schema-2 images must not verify");
        assert!(err.to_string().contains("неожиданный размер"), "{err}");
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn legacy_schema2_without_bad_blocks_verifies_and_publishes_v2() {
        let parent = tmpdir("legacyok");
        let id = "AABBCCDDEEFF0011";
        let (dir, env_raw) = legacy_capture(&parent, &[], id, true);
        let opened = open_or_start(&parent, &env_raw).unwrap();
        let OpenedCapture::Done(report) = opened else {
            panic!("legacy clean capture must be Done");
        };
        assert_eq!(report.status, Status::Complete);
        assert!(dir.join(jb_core::backup_catalog::MANIFEST).is_file());
        // publish_v2 verifies the manifest even when backup.json exists:
        // corrupting a recorded file must make it fail.
        std::fs::write(dir.join("env.txt"), b"corrupted").unwrap();
        assert!(publish_v2(&dir).is_err());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn open_or_start_done_rejects_a_renamed_foreign_capture() {
        let parent = tmpdir("legacyforeign");
        let id = "AABBCCDDEEFF0011";
        let (dir, env_raw) = legacy_capture(&parent, &[], id, false);
        // Same directory key (id), but stored environment is another board.
        std::fs::write(dir.join("env-export.bin"), test_env("FFFFFFFFFFFFFFFF")).unwrap();
        let err = open_or_start(&parent, &env_raw).unwrap_err();
        assert!(err.to_string().contains("принадлежит колонке"), "{err}");
        std::fs::remove_dir_all(&parent).unwrap();
    }

    /// The layout from the real platform's DTB: cumulative offsets,
    /// tpl/data at zero, the platform gate, and the resolved shifted map.
    #[test]
    fn mini_layout_derives_from_a_mini_dtb() {
        let blob = mini_dtb();
        let partitions = layout_from_dtb(&blob, PLATFORM_TPL_START, nand::NAND_SIZE).unwrap();
        ensure_platform(&partitions).unwrap();
        assert_eq!(partitions.len(), 8);
        assert_eq!(partitions[0], ("bootloader".into(), 0, FIP_SIZE));
        assert_eq!(partitions[1], ("tpl".into(), 0x80_0000, TPL_SIZE));
        assert_eq!(partitions[7], ("data".into(), 0xb20_0000, 0x4e0_0000));
        assert_eq!(partitions[7].1 + partitions[7].2, nand::NAND_SIZE);
        let resolved = resolve_device_layout(&blob, &BadBlockTable::empty()).unwrap();
        assert_eq!(resolved.len(), 8);
        assert_eq!(resolved[0].off, 0);
        assert_eq!(resolved[0].logical_size, FIP_SIZE);
        // the platform gate rejects someone else's DTB
        let mut wrong = blob.clone();
        let n = wrong.len() - 1;
        wrong[n] ^= 0xff;
        assert!(resolve_device_layout(&wrong, &BadBlockTable::empty()).is_err());
    }

    #[test]
    fn dtb_slots_prefer_env_boot_part() {
        assert_eq!(
            dtb_slots(Some("boot_part=boot_b\nx=1")),
            ["boot_b", "boot_a"]
        );
        assert_eq!(dtb_slots(Some("x=1")), ["boot_a", "boot_b"]);
        assert_eq!(dtb_slots(Some("boot_part=capsulejb")), ["boot_a", "boot_b"]);
        assert_eq!(dtb_slots(None), ["boot_a", "boot_b"]);
    }

    #[test]
    fn device_id_parses_and_validates() {
        assert_eq!(
            device_id(&test_env("0394A722CE668914")).unwrap(),
            "0394A722CE668914"
        );
        assert_eq!(
            device_id(&test_env("deadbeef01234567")).unwrap(),
            "DEADBEEF01234567"
        );
        assert!(
            device_id(&env_bytes("bootcmd=x\n")).is_err(),
            "нет deviceid"
        );
        assert!(device_id(&test_env("short")).is_err(), "слишком короткий");
        assert!(device_id(&test_env("0394A722CE66891!")).is_err(), "не hex");
        assert!(
            device_id(&test_env(&"A".repeat(33))).is_err(),
            "слишком длинный"
        );
        assert!(
            device_id(&env_bytes("garbage without nul")).is_err(),
            "некорректное окружение"
        );
    }

    #[test]
    fn open_or_start_refuses_foreign_running_and_failed_directories() {
        let parent = tmpdir("openstart");
        let env_raw = test_env("0394A722CE668914");
        let dir = match open_or_start(&parent, &env_raw).unwrap() {
            OpenedCapture::Run(p) => p,
            OpenedCapture::Done(_) => panic!("новый каталог не Done"),
        };
        // a directory with someone else's environment is refused when
        // resumed
        let other = test_env("FFFFFFFFFFFFFFFF");
        let mp = dir.join("manifest.json");
        let mut m: Manifest = serde_json::from_slice(&std::fs::read(&mp).unwrap()).unwrap();
        m.schema = 3;
        std::fs::write(&mp, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
        std::fs::write(
            dir.join("env-export.bin"),
            env_bytes("deviceid=FFFFFFFFFFFFFFFF\n"),
        )
        .unwrap();
        assert!(
            open_or_start(&parent, &other).is_err() || open_or_start(&parent, &env_raw).is_err()
        );
        // A failed attempt belonging to another device must not be moved.
        m.status = Status::Failed;
        m.error = Some("test".into());
        std::fs::write(&mp, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
        assert!(open_or_start(&parent, &env_raw).is_err());
        std::fs::remove_dir_all(&parent).unwrap();
    }
}
