//! Offline inspection of the Buildroot system selected by the bootloader.

use anyhow::{Context, Result, bail, ensure};
use jb_core::backup_catalog::BackupEntry;
use jb_core::firmware::{BootSlot, DEVINFO, FirmwareInfo, MAX_DEVINFO_SIZE};
use squinter::squashfs::SquashFS;
use std::io::{Cursor, Read};

pub fn read(entry: &BackupEntry) -> Result<FirmwareInfo> {
    let misc = entry.read_image("misc", 1024 * 1024)?;
    FirmwareInfo::from_backup(entry, active_slot(&misc)?, read_devinfo)
}

fn read_devinfo(image: &[u8]) -> Result<Vec<u8>> {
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
fn active_slot(misc: &[u8]) -> Result<BootSlot> {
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
mod tests {
    use super::*;

    fn misc(a: [u8; 3], b: [u8; 3]) -> Vec<u8> {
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
