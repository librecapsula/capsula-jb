//! RK3308 stock OTA. Offsets in RKFW are absolute, those in the nested
//! RKAF are relative to its magic. The whole file (including the trailing
//! CRC and MD5) is pinned by jb-core before parsing.

use crate::firmware::read_devinfo;
use crate::gpt::{Gpt, GptEntry};
use anyhow::{Context, Result, ensure};
use jb_core::firmware::BootSlot;
use jb_core::ota::Update;

const BLOCK: usize = 2048;

struct Package<'a> {
    layout: &'a str,
    boot: &'a [u8],
    system: &'a [u8],
    vbmeta: &'a [u8],
}

fn number(bytes: &[u8], offset: usize) -> Result<usize> {
    let field = bytes
        .get(offset..offset + 4)
        .context("короткий заголовок RKFW/RKAF")?;
    Ok(u32::from_le_bytes(field.try_into()?) as usize)
}

fn parse(data: &[u8]) -> Result<Package<'_>> {
    ensure!(
        data.starts_with(b"RKFW\x66\0") && data.get(21..25) == Some(b"8033"),
        "ожидался RKFW для RK3308"
    );
    let start = number(data, 33)?;
    let len = number(data, 37)?;
    ensure!(
        number(data, 25)? == 102
            && number(data, 29)?.checked_add(102) == Some(start)
            && start.checked_add(len) == data.len().checked_sub(32)
            && len >= BLOCK + 4,
        "неверные границы RKAF"
    );
    let archive = &data[start..data.len() - 32];
    let payload = &archive[..len - 4];
    ensure!(
        payload.starts_with(b"RKAF")
            && number(payload, 4)? == payload.len()
            && payload[8..].starts_with(b"RK3308\0")
            && number(payload, 136)? == 6,
        "неверный заголовок RKAF"
    );

    // 44.90 has six 112-byte records. The vendor leaves arbitrary bytes
    // after each NUL, and the block count includes alignment padding.
    let mut next = BLOCK;
    let mut entry = |index: usize, name: &str, file: &str| -> Result<&[u8]> {
        let row = &payload[140 + index * 112..][..112];
        ensure!(
            row[..32].split(|b| *b == 0).next() == Some(name.as_bytes())
                && row[32..96].split(|b| *b == 0).next() == Some(file.as_bytes()),
            "ожидался {file} в RKAF"
        );
        let offset = number(row, 96)?;
        let size = number(row, 108)?;
        let blocks = number(row, 104)?;
        ensure!(
            offset == next && size > 0 && blocks == size.div_ceil(BLOCK),
            "неверная запись {file}"
        );
        next = offset
            .checked_add(blocks.checked_mul(BLOCK).context("размер RKAF")?)
            .context("смещение RKAF")?;
        ensure!(next <= payload.len(), "обрезанный файл {file}");
        Ok(&payload[offset..offset + size])
    };
    entry(0, "package-file", "package-file")?;
    let parameter = entry(1, "parameter", "parameter.txt")?;
    entry(2, "bootloader", "miniloader-img.bin")?;
    let boot = entry(3, "boot", "boot.img")?;
    let system = entry(4, "rootfs", "rootfs_dmv.img")?;
    let vbmeta = entry(5, "vbmeta", "vbmeta.img")?;
    ensure!(
        next == payload.len()
            && boot.starts_with(b"ANDROID!")
            && system.starts_with(b"hsqs")
            && vbmeta.starts_with(b"AVB0"),
        "неверные образы RKAF"
    );
    ensure!(
        parameter.starts_with(b"PARM")
            && number(parameter, 4)?.checked_add(12) == Some(parameter.len()),
        "повреждён parameter.txt"
    );
    let layout = std::str::from_utf8(&parameter[8..parameter.len() - 4])?
        .lines()
        .find_map(|s| s.strip_prefix("CMDLINE:mtdparts=rk29xxnand:"))
        .context("нет разметки в parameter.txt")?;
    Ok(Package {
        layout,
        boot,
        system,
        vbmeta,
    })
}

fn partition<'a>(gpt: &'a Gpt, layout: &str, name: &str) -> Result<&'a GptEntry> {
    let mut entries = gpt.entries.iter().filter(|e| e.name == name);
    let part = entries
        .next()
        .with_context(|| format!("в GPT нет {name}"))?;
    let expected = format!("0x{:08X}@0x{:08X}({name})", part.sectors, part.first_lba);
    ensure!(
        entries.next().is_none()
            && part.last_lba <= u32::MAX as u64
            && layout.split(',').any(|entry| entry == expected),
        "разметка {name} в GPT не совпадает с прошивкой"
    );
    Ok(part)
}

pub(crate) struct Image {
    pub name: &'static str,
    pub lba: u32,
    pub bytes: Vec<u8>,
}

impl Package<'_> {
    fn images(&self, slot: BootSlot, gpt: &Gpt) -> Result<Vec<Image>> {
        // Only these three slot images are installed. Never use a package
        // offset as a flash address, or write parameter, loader or misc.
        let mut images = Vec::new();
        for (name, data) in [
            (slot.system_partition(), self.system),
            (slot.boot_partition(), self.boot),
            (slot.vbmeta_partition(), self.vbmeta),
        ] {
            let part = partition(gpt, self.layout, name)?;
            let sectors = data.len().div_ceil(512);
            ensure!(
                sectors as u64 <= part.sectors,
                "образ больше раздела {name}"
            );
            let mut bytes = vec![0; sectors * 512];
            bytes[..data.len()].copy_from_slice(data);
            images.push(Image {
                name,
                lba: part.first_lba as u32,
                bytes,
            });
        }
        Ok(images)
    }
}

pub(crate) fn prepare(data: &[u8], update: &Update, gpt: &Gpt) -> Result<(u32, Vec<Image>)> {
    let package = parse(data)?;
    update.verify_devinfo(&read_devinfo(package.system)?)?;
    let misc = partition(gpt, package.layout, "misc")?;
    Ok((misc.first_lba as u32, package.images(update.slot(), gpt)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jb_core::firmware::FirmwareInfo;
    use jb_core::model::Model;

    fn gpt() -> Gpt {
        let entries = [
            ("misc", 24576, 2048),
            ("boot_b", 59600, 32976),
            ("system_b", 180640, 88064),
            ("vbmeta_b", 270752, 2048),
        ]
        .into_iter()
        .map(|(name, first_lba, sectors)| GptEntry {
            idx: 0,
            name: name.into(),
            first_lba,
            last_lba: first_lba + sectors - 1,
            sectors,
        })
        .collect();
        Gpt {
            entries,
            first_usable_lba: 34,
            last_usable_lba: 447454,
            entries_end_lba: 34,
        }
    }

    fn sample() -> Vec<u8> {
        // Minimal RKFW with six one-block files and nonzero name padding.
        let mut data = vec![0; 128 + 7 * 2048 + 4 + 32];
        data[..6].copy_from_slice(b"RKFW\x66\0");
        data[21..25].copy_from_slice(b"8033");
        data[25..29].copy_from_slice(&102u32.to_le_bytes());
        data[29..33].copy_from_slice(&26u32.to_le_bytes());
        data[33..37].copy_from_slice(&128u32.to_le_bytes());
        data[37..41].copy_from_slice(&14340u32.to_le_bytes());
        let af = &mut data[128..];
        af[..4].copy_from_slice(b"RKAF");
        af[4..8].copy_from_slice(&14336u32.to_le_bytes());
        af[8..14].copy_from_slice(b"RK3308");
        af[136..140].copy_from_slice(&6u32.to_le_bytes());
        let layout = b"CMDLINE:mtdparts=rk29xxnand:0x000080D0@0x0000E8D0(boot_b),0x00015800@0x0002C1A0(system_b),0x00000800@0x000421A0(vbmeta_b)\n";
        let parameter = [
            &b"PARM"[..],
            &(layout.len() as u32).to_le_bytes(),
            layout,
            &[0; 4],
        ]
        .concat();
        for (i, (name, file, content)) in [
            ("package-file", "package-file", &b"list"[..]),
            ("parameter", "parameter.txt", &parameter),
            ("bootloader", "miniloader-img.bin", b"BOOT"),
            ("boot", "boot.img", b"ANDROID!"),
            ("rootfs", "rootfs_dmv.img", b"hsqs"),
            ("vbmeta", "vbmeta.img", b"AVB0"),
        ]
        .into_iter()
        .enumerate()
        {
            let row = &mut af[140 + i * 112..][..112];
            row[..name.len()].copy_from_slice(name.as_bytes());
            row[31] = 0xff;
            row[32..32 + file.len()].copy_from_slice(file.as_bytes());
            let start = (i + 1) * 2048;
            row[96..100].copy_from_slice(&(start as u32).to_le_bytes());
            row[104..108].copy_from_slice(&1u32.to_le_bytes());
            row[108..112].copy_from_slice(&(content.len() as u32).to_le_bytes());
            af[start..start + content.len()].copy_from_slice(content);
        }
        data
    }

    #[test]
    fn only_the_selected_gpt_slot_is_planned_and_every_target_must_fit() {
        let data = sample();
        let package = parse(&data).unwrap();
        let mut table = gpt();
        let plan = package.images(BootSlot::B, &table).unwrap();
        assert_eq!(
            plan.iter()
                .map(|img| (img.name, img.lba))
                .collect::<Vec<_>>(),
            [
                ("system_b", 180640),
                ("boot_b", 59600),
                ("vbmeta_b", 270752)
            ]
        );
        assert_eq!(&plan[0].bytes[..4], b"hsqs");
        assert_eq!(&plan[1].bytes[..8], b"ANDROID!");
        assert_eq!(plan[2].bytes.len(), 512);
        assert!(plan[2].bytes[4..].iter().all(|&b| b == 0));
        assert!(package.images(BootSlot::A, &table).is_err());
        table.entries[3].first_lba += 1;
        assert!(package.images(BootSlot::B, &table).is_err());
    }

    #[test]
    fn rejects_truncated_misnamed_or_overlapping_rkaf_entries() {
        let data = sample();
        for end in [0, 40, 128, 256, data.len() - 1] {
            assert!(parse(&data[..end]).is_err());
        }
        let last = 128 + 140 + 5 * 112;
        for offset in [
            33,
            37,
            128,
            128 + 136,
            last,
            last + 32,
            last + 96,
            last + 104,
            last + 111,
        ] {
            let mut bad = data.clone();
            bad[offset] ^= 0x80;
            assert!(parse(&bad).is_err());
        }
    }

    #[test]
    #[ignore = "downloads real RKFW packages from the VK CDN, no USB"]
    fn real_rkfw() {
        for platform in [
            "Capsule-14",
            "Capsule-15",
            "Capsula-mini-2",
            "Capsula-mini-4",
            "Capsula-mini-5",
        ] {
            let update = Update::new(
                Model::Capsula,
                FirmwareInfo {
                    active_slot: BootSlot::B,
                    platform: platform.into(),
                    fw_version: "41.4".into(),
                },
            )
            .unwrap();
            let data = update.download(&|_| {}).unwrap();
            let (misc, images) = prepare(&data, &update, &gpt()).unwrap();
            assert_eq!(misc, 24576);
            assert_eq!(images[2].bytes.len(), 11 * 512);
        }
    }
}
