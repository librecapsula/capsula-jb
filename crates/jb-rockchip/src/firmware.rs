//! Inspect the running slot on the speaker and both Buildroot systems in a backup.

use crate::backup::CHUNK_SECTORS;
use crate::gpt::{Gpt, GptEntry, LBA_SIZE};
use anyhow::{Context, Result, bail, ensure};
use jb_core::backup_catalog::BackupEntry;
use jb_core::firmware::{
    BootSlot, DEVINFO, FirmwareInfo, MAX_DEVINFO_SIZE, MAX_SYSTEM_SIZE, Reader,
};
use jb_core::progress::{Progress, ProgressFn};
use squinter::squashfs::SquashFS;
use std::io::{Cursor, Read};

pub const READER: Reader = Reader {
    active_slot: |entry| active_slot(&entry.read_image("misc", 1024 * 1024)?),
    read_devinfo,
};

pub fn read(entry: &BackupEntry) -> Result<FirmwareInfo> {
    READER.read_active(entry)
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

fn validate_ab(ab: &[u8]) -> Result<()> {
    let ab = ab.get(..32).context("короткая запись A/B")?;
    ensure!(
        &ab[..4] == b"\0AB0" && ab[4] == 1,
        "неизвестная разметка A/B"
    );
    ensure!(
        crc32fast::hash(&ab[..28]).to_be_bytes() == ab[28..],
        "неверная CRC разметки A/B"
    );
    for slot in [&ab[8..12], &ab[12..16]] {
        let (priority, tries, successful) = (slot[0], slot[1], slot[2]);
        ensure!(
            priority <= 15 && tries <= 7 && successful <= 1,
            "некорректный слот A/B"
        );
    }
    Ok(())
}

/// Repair the sector at misc + 2048 only when both raw priorities are zero.
/// Exhausted attempts or equal priorities alone do not authorize a repair.
pub(crate) fn firstgen_ab_repair(sector: &[u8; LBA_SIZE]) -> Result<Option<[u8; LBA_SIZE]>> {
    validate_ab(sector)?;
    if sector[8] != 0 || sector[12] != 0 {
        return Ok(None);
    }
    let mut repaired = *sector;
    repaired[8..11].copy_from_slice(&[15, 7, 0]);
    repaired[12..15].copy_from_slice(&[14, 7, 0]);
    let crc = crc32fast::hash(&repaired[..28]);
    repaired[28..32].copy_from_slice(&crc.to_be_bytes());
    Ok(Some(repaired))
}

/// AvbABData lives at offset 2048 in misc. Other copies of the magic
/// elsewhere in misc can contain obsolete boot decisions.
pub(crate) fn active_slot(misc: &[u8]) -> Result<BootSlot> {
    let ab = misc.get(2048..2080).context("короткий раздел misc")?;
    validate_ab(ab)?;
    let priority = |slot: &[u8]| {
        if slot[2] == 1 || slot[1] > 0 {
            slot[0]
        } else {
            0
        }
    };
    match priority(&ab[8..12]).cmp(&priority(&ab[12..16])) {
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
    fn firstgen_repairs_the_captured_record_without_touching_the_sector_tail() {
        let mut sector = [0xa5; LBA_SIZE];
        hex::decode_to_slice(
            "004142300100000000000000000000000100000000000000000000006f76ab0b",
            &mut sector[..32],
        )
        .unwrap();
        let repaired = firstgen_ab_repair(&sector).unwrap().unwrap();
        assert_eq!(
            hex::encode(&repaired[..32]),
            "00414230010000000f0700000e070000010000000000000000000000e254a9d0"
        );
        assert_eq!(repaired[32..], sector[32..]);
        assert_eq!(firstgen_ab_repair(&repaired).unwrap(), None);
    }

    #[test]
    fn zero_priorities_reset_stale_attempts_and_success_but_preserve_reserved_bytes() {
        let mut sector = [0xa5; LBA_SIZE];
        sector[..6].copy_from_slice(b"\0AB0\x01\x00");
        sector[8..11].copy_from_slice(&[0, 0, 1]);
        sector[12..15].copy_from_slice(&[0, 2, 0]);
        let crc = crc32fast::hash(&sector[..28]);
        sector[28..32].copy_from_slice(&crc.to_be_bytes());
        let repaired = firstgen_ab_repair(&sector).unwrap().unwrap();
        assert_eq!(repaired[..8], sector[..8]);
        assert_eq!(repaired[8..16], [15, 7, 0, 0xa5, 14, 7, 0, 0xa5]);
        assert_eq!(repaired[16..28], sector[16..28]);
        let mut data = vec![0; 2048];
        data.extend_from_slice(&repaired);
        assert_eq!(active_slot(&data).unwrap(), BootSlot::A);
    }

    #[test]
    fn firstgen_preserves_any_nonzero_priority_even_when_no_slot_can_be_selected() {
        for (a, b) in [
            ([15, 0, 1], [0; 3]),
            ([0; 3], [14, 1, 0]),
            ([15, 0, 1], [15, 0, 1]),
            ([15, 0, 0], [14, 0, 0]),
            ([0; 3], [1, 0, 0]),
        ] {
            let mut sector = [0; LBA_SIZE];
            sector[..32].copy_from_slice(&misc(a, b)[2048..]);
            assert_eq!(firstgen_ab_repair(&sector).unwrap(), None, "{a:?} {b:?}");
        }
    }

    #[test]
    fn firstgen_rejects_bad_metadata_before_considering_repair() {
        let mut sector = [0; LBA_SIZE];
        sector[..32].copy_from_slice(&misc([0; 3], [0; 3])[2048..]);
        for (index, value) in [(1, 0), (4, 2), (8, 16), (9, 8), (14, 2)] {
            let mut bad = sector;
            bad[index] = value;
            let crc = crc32fast::hash(&bad[..28]);
            bad[28..32].copy_from_slice(&crc.to_be_bytes());
            assert!(firstgen_ab_repair(&bad).is_err(), "byte {index}");
        }
        sector[28] ^= 1;
        assert!(firstgen_ab_repair(&sector).is_err());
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
