//! Check the published Rockchip inventory against its saved GPT without USB.
use crate::gpt::{Gpt, LBA_SIZE};
use anyhow::{Context, Result, ensure};
use jb_core::backup_catalog::BackupEntry;
use jb_core::backup_store::{dir_name, image_name};
use jb_core::model::Model;
use std::collections::{HashMap, HashSet};
use std::path::Path;

const GPT_BYTES: u64 = 34 * LBA_SIZE as u64;

/// Old builds wrote serial.txt only after the last partition.
pub(crate) fn check_incomplete(dir: &Path, serial: &str) -> Result<()> {
    let path = dir.join(".gpt.bin");
    let meta = path
        .symlink_metadata()
        .context("неизвестный каталог бэкапа")?;
    ensure!(
        meta.is_file() && meta.len() == GPT_BYTES,
        "неверный файл GPT"
    );
    let gpt = Gpt::parse(&std::fs::read(path)?)?;
    let table = dir.join("partition_table.tsv");
    let meta = table.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= 65536 && std::fs::read_to_string(table)? == gpt.to_tsv(),
        "таблица не соответствует GPT"
    );
    let stored = dir.join("serial.txt");
    if stored.try_exists()? {
        let meta = stored.symlink_metadata()?;
        ensure!(
            meta.is_file()
                && meta.len() <= 1024
                && std::fs::read_to_string(stored)?.trim() == serial,
            "бэкап другой колонки"
        );
    }
    Ok(())
}

pub(crate) fn layout(entry: &BackupEntry) -> Result<Gpt> {
    let m = &entry.manifest;
    m.ensure_complete()?;
    ensure!(
        m.extras
            .iter()
            .any(|e| e.role == "gpt" && e.file == ".gpt.bin" && e.size == GPT_BYTES),
        "в бэкапе нет корректной .gpt.bin"
    );
    let bytes = entry.read_extra("gpt", GPT_BYTES)?;
    let gpt = Gpt::parse(&bytes).context("проверка GPT из бэкапа")?;
    ensure!(gpt.find("userdata").is_some(), "в GPT бэкапа нет userdata");
    // Returning misc changes the A/B selection. A backup that cannot
    // restore both slots must never be treated as a rollback point.
    ensure!(
        gpt.find("misc").is_none()
            || ["boot_a", "boot_b", "system_a", "system_b"]
                .iter()
                .all(|name| gpt.find(name).is_some()),
        "для восстановления misc нужны оба загрузочных слота"
    );
    let mut remaining = HashMap::new();
    for part in &gpt.entries {
        ensure!(
            !part.name.trim().is_empty() && remaining.insert(part.name.as_str(), part).is_none(),
            "пустое или повторное имя раздела в GPT"
        );
    }
    for img in &m.images {
        let part = remaining
            .remove(img.partition.as_str())
            .with_context(|| format!("неизвестный или повторный раздел {}", img.partition))?;
        ensure!(
            img.file == image_name(part.idx, &part.name)
                && Some(img.size) == part.sectors.checked_mul(LBA_SIZE as u64),
            "образ {} не соответствует GPT",
            img.partition
        );
    }
    ensure!(remaining.is_empty(), "в бэкапе отсутствуют разделы GPT");
    Ok(gpt)
}

fn check_file(entry: &BackupEntry, file: &str, size: u64, hash: &str) -> Result<()> {
    let meta = entry
        .dir
        .join(file)
        .symlink_metadata()
        .with_context(|| format!("файл {file}"))?;
    ensure!(
        meta.is_file() && size > 0 && meta.len() == size,
        "неверный файл или размер {file}"
    );
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "некорректная контрольная сумма SHA256 для {file}"
    );
    Ok(())
}

/// Read only small metadata files. Full image hashing belongs to verify().
pub(crate) fn inspect(entry: &BackupEntry, serial: &str) -> Result<()> {
    inspect_for(Model::Capsula, entry, serial)
}

pub(crate) fn inspect_for(model: Model, entry: &BackupEntry, serial: &str) -> Result<()> {
    entry.ensure_identity(model, serial)?;
    let m = &entry.manifest;
    ensure!(
        !serial.trim().is_empty()
            && entry.dir.file_name().and_then(|n| n.to_str()) == Some(m.serial.as_str())
            && entry.dir.symlink_metadata()?.is_dir(),
        "каталог не соответствует серийному номеру"
    );
    let gpt = layout(entry)?;
    let mut roles = HashSet::new();
    for extra in &m.extras {
        let role = extra.role.as_str();
        ensure!(roles.insert(role), "повторное поле {role} в бэкапе");
        match (role, extra.file.as_str()) {
            ("gpt", ".gpt.bin") => continue,
            ("serial", "serial.txt") => {
                let raw = entry.read_extra(role, 1024)?;
                let stored = std::str::from_utf8(&raw)?.trim();
                // Offline callers only know the directory key. With a raw USB
                // serial also compare the original, before filename sanitizing.
                ensure!(
                    !stored.is_empty()
                        && dir_name(stored) == m.serial
                        && (serial == m.serial || stored == serial.trim()),
                    "серийный номер в serial.txt принадлежит другой колонке"
                );
            }
            ("partition-table", "partition_table.tsv") => {
                ensure!(
                    entry.read_extra(role, 64 * 1024)? == gpt.to_tsv().as_bytes(),
                    "partition_table.tsv не соответствует GPT"
                );
            }
            ("idblock", "idblock.bin") if extra.size == 4 * LBA_SIZE as u64 => {
                check_file(entry, &extra.file, extra.size, &extra.sha256)?;
            }
            _ => anyhow::bail!("некорректный служебный файл {}", extra.file),
        }
    }

    for img in &m.images {
        check_file(entry, &img.file, img.size, &img.sha256)?;
    }
    Ok(())
}

pub(crate) fn verify(entry: &BackupEntry) -> Result<()> {
    inspect(entry, &entry.manifest.serial)?;
    Ok(entry.verify()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jb_core::backup_catalog::{BackupManifest, FORMAT, FileEntry, ImageEntry, Status};
    use jb_core::backup_store::file_sha256;
    use std::{fs, path::Path};

    fn sample(root: &Path, names: [&str; 2]) -> Result<BackupEntry> {
        let dir = root.join("ABC_DEF");
        fs::create_dir(&dir)?;
        let gpt = crate::common::synth_gpt(&[(names[0], 128, 1), (names[1], 256, 2)]);
        fs::write(dir.join(".gpt.bin"), &gpt)?;
        let mut images = Vec::new();
        for (i, partition) in names.into_iter().enumerate() {
            let file = format!("{:02}_{partition}.img", i + 1);
            let size = (i + 1) * 512;
            let path = dir.join(&file);
            fs::write(&path, vec![1; size])?;
            images.push(ImageEntry {
                partition: partition.into(),
                file,
                size: size as u64,
                sha256: file_sha256(&path)?,
                complete: true,
            });
        }
        let manifest = BackupManifest {
            format: FORMAT,
            model: Model::Capsula,
            serial: "ABC_DEF".into(),
            created_utc: "2026-01-01".into(),
            tool_version: "test".into(),
            status: Status::Complete,
            notes: vec![],
            images,
            extras: vec![FileEntry {
                role: "gpt".into(),
                file: ".gpt.bin".into(),
                size: gpt.len() as u64,
                sha256: file_sha256(&dir.join(".gpt.bin"))?,
            }],
        };
        Ok(BackupEntry { dir, manifest })
    }

    #[test]
    fn only_a_complete_set_of_gpt_images_is_valid() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut entry = sample(temp.path(), ["uboot", "userdata"])?;
        verify(&entry)?;
        entry.manifest.images[1].complete = false;
        assert!(verify(&entry).is_err());
        entry.manifest.images.pop();
        assert!(verify(&entry).is_err());
        entry.manifest.images.push(entry.manifest.images[0].clone());
        assert!(verify(&entry).is_err());
        Ok(())
    }

    #[test]
    fn missing_userdata_or_slot_images_cannot_form_a_rollback_point() -> Result<()> {
        for (names, reason) in [
            (["uboot", "trust"], "userdata"),
            (["misc", "userdata"], "misc"),
        ] {
            let temp = tempfile::tempdir()?;
            let entry = sample(temp.path(), names)?;
            assert!(verify(&entry).unwrap_err().to_string().contains(reason));
        }
        Ok(())
    }

    #[test]
    fn inspect_checks_serial_and_size_but_leaves_image_hashing_to_verify() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut entry = sample(temp.path(), ["uboot", "userdata"])?;
        let serial = entry.dir.join("serial.txt");
        fs::write(&serial, "ABC:DEF")?;
        entry.manifest.extras.push(FileEntry {
            role: "serial".into(),
            file: "serial.txt".into(),
            size: 7,
            sha256: file_sha256(&serial)?,
        });
        verify(&entry)?;
        inspect(&entry, "ABC:DEF")?;
        assert!(inspect(&entry, "ABC/DEF").is_err());
        let image = entry.dir.join("02_userdata.img");
        fs::write(&image, [2; 1024])?;
        inspect(&entry, "ABC:DEF")?;
        assert!(verify(&entry).is_err());
        fs::write(&image, [2; 512])?;
        assert!(inspect(&entry, "ABC:DEF").is_err());
        // Even a matching manifest and hash cannot override the GPT size.
        entry.manifest.images[1].size = 512;
        entry.manifest.images[1].sha256 = file_sha256(&image)?;
        assert!(verify(&entry).is_err());
        Ok(())
    }
}
