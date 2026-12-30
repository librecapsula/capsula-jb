//! Only a complete, fully readable rollback is allowed. Check the target
//! before confirmation and again before loading every byte for writing.

use super::{device_error, prepare_full_read};
use crate::backup::GUARD_LBA;
use crate::gpt::Gpt;
use anyhow::{Context, Result, ensure};
use jb_core::backup::{IncompatibleLayout, InvalidBackup};
use jb_core::backup_catalog::{BackupEntry, FileEntry};
use jb_core::progress::ProgressFn;
use jb_core::scenario::RestoreSet;
use rockusb::{LoaderSession, Transport};

/// Both a normal flash with a rollback point and an actual rollback must
/// target the same layout. A changed device does not invalidate the backup.
pub(super) fn check_layout(entry: &BackupEntry, live: &Gpt) -> Result<()> {
    let saved = crate::inventory::layout(entry).context(InvalidBackup)?;
    ensure!(
        saved.entries == live.entries,
        IncompatibleLayout("разметка колонки отличается от бэкапа")
    );
    ensure!(
        live.entries
            .iter()
            .all(|p| p.last_lba <= u64::from(u32::MAX)),
        "раздел за пределами адресного пространства загрузчика"
    );
    Ok(())
}

fn target<T: Transport>(
    session: &mut LoaderSession<T>,
    restricted: bool,
    entry: &BackupEntry,
    progress: ProgressFn,
) -> Result<Gpt> {
    ensure!(
        !restricted,
        "Загрузчик не позволяет проверить восстановление всех разделов."
    );
    let (live, _) = crate::session::read_gpt(session, progress)
        .map_err(device_error)
        .context("не удалось прочитать GPT колонки")?;
    check_layout(entry, &live)?;
    if live
        .entries
        .iter()
        .any(|p| p.last_lba >= u64::from(GUARD_LBA))
    {
        prepare_full_read(session, progress).context("проверка доступности чтения")?;
    }
    Ok(live)
}

pub(super) fn plan<T: Transport>(
    session: &mut LoaderSession<T>,
    restricted: bool,
    entry: BackupEntry,
    progress: ProgressFn,
) -> Result<RestoreSet> {
    target(session, restricted, &entry, progress)?;
    let extra_bytes = raw_areas(&entry).map(|(area, _)| area.size).sum();
    let note = if raw_areas(&entry).any(|(area, _)| area.role == "idblock") {
        "Также восстановим GPT и idblock."
    } else {
        "Также восстановим GPT."
    };
    Ok(RestoreSet {
        entry,
        note,
        extra_bytes,
    })
}

pub(super) fn write<T: Transport>(
    session: &mut LoaderSession<T>,
    restricted: bool,
    set: &RestoreSet,
    progress: ProgressFn,
) -> Result<()> {
    let entry = &set.entry;
    let live = target(session, restricted, entry, progress)?;

    // All images and raw areas are pinned before the first write.
    let mut images = Vec::new();
    for img in &entry.manifest.images {
        let part = live
            .find(&img.partition)
            .context("нет раздела на колонке")?;
        let bytes = entry
            .read_image(&img.partition, img.size)
            .context(InvalidBackup)?;
        images.push((part.name.as_str(), u32::try_from(part.first_lba)?, bytes));
    }
    for (area, lba) in raw_areas(entry) {
        let bytes = entry
            .read_extra(&area.role, area.size)
            .context(InvalidBackup)?;
        images.push((area.role.as_str(), lba, bytes));
    }
    // Apply the slot choice only after all images and raw areas passed.
    images.sort_by_key(|(name, _, _)| *name == "misc");
    for (name, lba, bytes) in images {
        crate::flash::write_verified(session, lba, name, &bytes, false, progress)
            .map_err(device_error)
            .with_context(|| format!("восстановление {name}"))?;
    }
    Ok(())
}

/// Older complete manifests can lack idblock. Never infer it from disk.
fn raw_areas(entry: &BackupEntry) -> impl Iterator<Item = (&FileEntry, u32)> {
    [("gpt", 1), ("idblock", 0x40)]
        .into_iter()
        .filter_map(|(role, lba)| {
            entry
                .manifest
                .extras
                .iter()
                .find(|e| e.role == role)
                .map(|e| (e, lba))
        })
}
