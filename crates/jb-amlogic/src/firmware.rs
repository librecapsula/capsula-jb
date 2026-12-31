//! Inspect the active rootfs on the Mini's NAND and both slots in a capture.

use anyhow::{Context, Result, bail, ensure};
use jb_core::backup_catalog::BackupEntry;
use jb_core::firmware::{BootSlot, DEVINFO, FirmwareInfo, MAX_DEVINFO_SIZE, Reader};
use ubifs::reader::Ubifs;
use ubifs::ubi::{Dump, UbiGeometry};

pub const READER: Reader = Reader {
    active_slot: |entry| {
        let env = entry.read_extra("env-text", amlogic::ENV_SIZE as u64)?;
        active_slot(std::str::from_utf8(&env)?)
    },
    read_devinfo,
};

pub fn read(entry: &BackupEntry) -> Result<FirmwareInfo> {
    READER.read_active(entry)
}

/// Unlike DTB probing, falling back to the other slot would silently
/// report a different firmware. Require all available hints to agree.
pub(crate) fn active_slot(env: &str) -> Result<BootSlot> {
    let mut selected = None;
    for line in env.lines() {
        let slot = match line.split_once('=') {
            Some(("active_slot", "_a") | ("boot_part", "boot_a")) => BootSlot::A,
            Some(("active_slot", "_b") | ("boot_part", "boot_b")) => BootSlot::B,
            Some(("active_slot" | "boot_part", _)) => bail!("неизвестный слот A/B"),
            _ => continue,
        };
        ensure!(
            selected.is_none_or(|old| old == slot),
            "противоречивые данные о слоте A/B"
        );
        selected = Some(slot);
    }
    selected.context("нет активного слота в окружении U-Boot")
}

pub(crate) fn read_devinfo(image: &[u8]) -> Result<Vec<u8>> {
    let geom = UbiGeometry::from_peb_size(amlogic::bbt::PEB_SIZE, amlogic::nand::PAGE_SIZE);
    let dump = Dump::parse(image, geom)?;
    let (id, volume) = dump
        .vtbl
        .iter()
        .enumerate()
        .find(|(_, v)| v.name_str() == "rootfs")
        .context("нет тома rootfs")?;
    ensure!(
        volume.upd_marker == 0
            && volume.reserved_pebs as usize <= image.len() / geom.peb_size as usize,
        "незавершённый или неполный rootfs"
    );
    let fs = Ubifs::new_with_volume_size(dump.volume_lebs(id as u32), volume.reserved_pebs)?;
    let inum = fs.lookup(DEVINFO)?.context(DEVINFO)?;
    let inode = fs.ino_node(inum)?.context(DEVINFO)?;
    ensure!(
        inode.mode & 0o170000 == 0o100000 && inode.size <= MAX_DEVINFO_SIZE,
        "некорректный файл {DEVINFO}"
    );
    Ok(fs.read_file(inum, inode.size)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_selects_a_single_slot() {
        assert_eq!(
            active_slot("active_slot=_a\nboot_part=boot_a\n").unwrap(),
            BootSlot::A
        );
        assert_eq!(active_slot("boot_part=boot_b\n").unwrap(), BootSlot::B);
        assert_eq!(active_slot("active_slot=_b\r\n").unwrap(), BootSlot::B);
        assert!(active_slot("active_slot=_a\nboot_part=boot_b").is_err());
        assert!(active_slot("active_slot=_x").is_err());
        assert!(active_slot("cmd=boot_part=boot_b").is_err());
    }
}
