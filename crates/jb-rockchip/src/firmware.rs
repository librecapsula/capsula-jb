//! Inspect the Buildroot system selected by the bootloader.

use crate::backup::CHUNK_SECTORS;
use crate::gpt::{Gpt, GptEntry, LBA_SIZE};
use anyhow::{Context, Result, bail, ensure};
use jb_core::backup_catalog::BackupEntry;
use jb_core::firmware::{BootSlot, DEVINFO, FirmwareInfo, MAX_DEVINFO_SIZE, MAX_SYSTEM_SIZE};
use jb_core::progress::{Progress, ProgressFn};
use squinter::squashfs::SquashFS;
use std::io::{Cursor, Read};

pub fn read(entry: &BackupEntry) -> Result<FirmwareInfo> {
    let misc = entry.read_image("misc", 1024 * 1024)?;
    FirmwareInfo::from_backup(entry, active_slot(&misc)?, read_devinfo)
}

pub(crate) fn partition<'a>(gpt: &'a Gpt, name: &str) -> Result<&'a GptEntry> {
    let mut entries = gpt.entries.iter().filter(|part| part.name == name);
    let part = entries
        .next()
        .with_context(|| format!("в GPT нет {name}"))?;
    ensure!(
        entries.next().is_none() && part.last_lba <= u32::MAX as u64,
        "некорректный раздел {name} в GPT"
    );
    Ok(part)
}

pub(crate) fn read_slot(
    gpt: &Gpt,
    mut read_lba: impl FnMut(u32, &mut [u8]) -> Result<()>,
) -> Result<BootSlot> {
    let misc = partition(gpt, "misc")?;
    ensure!(misc.sectors >= 5, "короткий раздел misc");
    let mut ab = [0; 5 * LBA_SIZE];
    read_lba(misc.first_lba as u32, &mut ab)?;
    active_slot(&ab)
}

/// Read just the A/B record and the selected system. The saved misc and
/// GPT may describe a different slot, even for the same serial number.
pub(crate) fn read_active_system(
    gpt: &Gpt,
    mut read_lba: impl FnMut(u32, &mut [u8]) -> Result<()>,
    progress: ProgressFn,
) -> Result<(BootSlot, Vec<u8>)> {
    let slot = read_slot(gpt, &mut read_lba)?;
    let image = read_partition(
        gpt,
        slot.system_partition(),
        MAX_SYSTEM_SIZE,
        read_lba,
        progress,
    )?;
    Ok((slot, image))
}

pub(crate) fn read_partition(
    gpt: &Gpt,
    partition_name: &str,
    max_size: u64,
    mut read_lba: impl FnMut(u32, &mut [u8]) -> Result<()>,
    progress: ProgressFn,
) -> Result<Vec<u8>> {
    let part = partition(gpt, partition_name)?;
    ensure!(
        part.sectors <= max_size / LBA_SIZE as u64,
        "слишком большой раздел {}",
        part.name
    );
    let mut image = vec![0; part.sectors as usize * LBA_SIZE];
    let name = format!("чтение {}", part.name);
    let bytes = image.len() as u64;
    progress(Progress::TransferStart {
        name: name.clone(),
        bytes,
    });
    let mut done = 0;
    for chunk in image.chunks_mut(CHUNK_SECTORS as usize * LBA_SIZE) {
        read_lba((part.first_lba + done / LBA_SIZE as u64) as u32, chunk)?;
        done += chunk.len() as u64;
        progress(Progress::TransferProgress {
            name: name.clone(),
            done,
            total: bytes,
        });
    }
    progress(Progress::TransferDone { name });
    Ok(image)
}

pub(crate) fn read_devinfo(image: &[u8]) -> Result<Vec<u8>> {
    let mut fs = SquashFS::new(Cursor::new(image)).context("SquashFS")?;
    let inode = fs.inode_from_path(DEVINFO)?;
    ensure!(inode.is_file(), "{DEVINFO} не является файлом");
    let mut data = Vec::new();
    fs.open_file_inode(&inode)?
        .take(MAX_DEVINFO_SIZE + 1)
        .read_to_end(&mut data)?;
    Ok(data)
}

/// AvbABData lives at offset 2048 in misc. Other copies of the magic
/// elsewhere in misc can contain obsolete boot decisions.
pub(crate) fn active_slot(misc: &[u8]) -> Result<BootSlot> {
    let ab = misc.get(2048..2080).context("короткий раздел misc")?;
    ensure!(
        &ab[..4] == b"\0AB0" && ab[4] == 1,
        "неизвестная разметка A/B"
    );
    ensure!(
        crc32fast::hash(&ab[..28]).to_be_bytes() == ab[28..],
        "неверная CRC разметки A/B"
    );
    let priority = |slot: &[u8]| -> Result<u8> {
        let (priority, tries, successful) = (slot[0], slot[1], slot[2]);
        ensure!(
            priority <= 15 && tries <= 7 && successful <= 1,
            "некорректный слот A/B"
        );
        Ok(if successful == 1 || tries > 0 {
            priority
        } else {
            0
        })
    };
    match priority(&ab[8..12])?.cmp(&priority(&ab[12..16])?) {
        std::cmp::Ordering::Greater => Ok(BootSlot::A),
        std::cmp::Ordering::Less => Ok(BootSlot::B),
        std::cmp::Ordering::Equal => bail!("не удалось выбрать слот A/B"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn misc(a: [u8; 3], b: [u8; 3]) -> Vec<u8> {
        let mut data = vec![0; 2080];
        let ab = &mut data[2048..];
        ab[..5].copy_from_slice(b"\0AB0\x01");
        ab[8..11].copy_from_slice(&a);
        ab[12..15].copy_from_slice(&b);
        let crc = crc32fast::hash(&ab[..28]);
        ab[28..].copy_from_slice(&crc.to_be_bytes());
        data
    }

    #[test]
    fn live_misc_selects_only_system_b_and_a_missing_slot_is_fatal() {
        let entries = [
            ("misc", 64, 5),
            ("system_a", 128, 16),
            ("system_b", 256, 8193),
        ]
        .into_iter()
        .map(|(name, first_lba, sectors)| GptEntry {
            name: name.into(),
            first_lba,
            sectors,
            last_lba: first_lba + sectors - 1,
            idx: 0,
        })
        .collect();
        let mut gpt = Gpt {
            entries,
            first_usable_lba: 34,
            last_usable_lba: 9000,
            entries_end_lba: 34,
        };
        let read = |lba, buf: &mut [u8]| {
            match lba {
                64 => buf[..2080].copy_from_slice(&misc([14, 0, 1], [15, 0, 1])),
                256 => buf.fill(0x12),
                8448 => buf.fill(0x34),
                _ => panic!("unexpected read at {lba}"),
            }
            Ok(())
        };
        let (slot, image) = read_active_system(&gpt, read, &|_| {}).unwrap();
        assert_eq!(slot, BootSlot::B);
        assert_eq!(image.len(), 8193 * 512);
        assert_eq!(image[0], 0x12);
        assert_eq!(&image[8192 * 512..], &[0x34; 512]);
        gpt.entries.pop();
        assert!(read_active_system(&gpt, read, &|_| {}).is_err());
    }

    #[test]
    fn priority_applies_only_to_bootable_slots() {
        let a = [15, 0, 1];
        let b = [14, 0, 1];
        assert_eq!(active_slot(&misc(a, b)).unwrap(), BootSlot::A);
        assert_eq!(active_slot(&misc(b, a)).unwrap(), BootSlot::B);
        assert_eq!(active_slot(&misc([15, 0, 0], b)).unwrap(), BootSlot::B);
        assert_eq!(active_slot(&misc([15, 1, 0], b)).unwrap(), BootSlot::A);
        assert!(active_slot(&misc(a, a)).is_err());
        assert!(active_slot(&misc([0; 3], [0; 3])).is_err());
        let mut bad = misc(a, b);
        bad[2056] ^= 1;
        assert!(active_slot(&bad).is_err());
        assert!(active_slot(&bad[..2060]).is_err());
    }
}
