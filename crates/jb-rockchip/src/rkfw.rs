//! RK3308 stock OTA. Offsets in RKFW are absolute, those in the nested
//! RKAF are relative to its magic. The whole file (including the trailing
//! CRC and MD5) is pinned by jb-core before parsing.

use crate::firmware::read_devinfo;
use crate::gpt::{Gpt, GptEntry, LBA_SIZE};
use anyhow::{Context, Result, ensure};
use jb_core::model::Model;
use jb_core::ota::Update;
use std::borrow::Cow;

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

fn parse(data: &[u8], model: Model) -> Result<Package<'_>> {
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

    // Both releases have six 112-byte records. The vendor leaves arbitrary bytes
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
    let (parameter, prefix) = match model {
        Model::PrestigioSmartvoice => {
            entry(1, "bootloader", "Image/MiniLoaderAll.bin")?;
            (entry(2, "parameter", "Image/parameter.txt")?, "Image/")
        }
        Model::Capsula => {
            let parameter = entry(1, "parameter", "parameter.txt")?;
            entry(2, "bootloader", "miniloader-img.bin")?;
            (parameter, "")
        }
        Model::CapsulaMiniAmlogic => anyhow::bail!("ожидалась модель Rockchip"),
    };
    let boot = entry(3, "boot", &format!("{prefix}boot.img"))?;
    let system = entry(4, "rootfs", &format!("{prefix}rootfs_dmv.img"))?;
    let vbmeta = entry(5, "vbmeta", &format!("{prefix}vbmeta.img"))?;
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
    let part = crate::firmware::partition(gpt, name)?;
    let expected = format!("0x{:08X}@0x{:08X}({name})", part.sectors, part.first_lba);
    ensure!(
        layout.split(',').any(|entry| entry == expected),
        "разметка {name} в GPT не совпадает с прошивкой"
    );
    Ok(part)
}

pub(crate) struct Image<'a> {
    pub name: &'static str,
    pub lba: u32,
    pub bytes: Cow<'a, [u8]>,
}

impl<'a> Package<'a> {
    fn images(&self, update: &Update, gpt: &Gpt) -> Result<Vec<Image<'a>>> {
        // Validate every target before the first write. Both slots can
        // share the package bytes unless the last sector needs padding.
        let mut images = Vec::new();
        for slot in update.target_slots() {
            for (name, data) in [
                (slot.system_partition(), self.system),
                (slot.boot_partition(), self.boot),
                (slot.vbmeta_partition(), self.vbmeta),
            ] {
                let part = partition(gpt, self.layout, name)?;
                let sectors = data.len().div_ceil(LBA_SIZE);
                ensure!(
                    sectors as u64 <= part.sectors,
                    "образ больше раздела {name}"
                );
                let mut bytes = Cow::Borrowed(data);
                if !data.len().is_multiple_of(LBA_SIZE) {
                    bytes.to_mut().resize(sectors * LBA_SIZE, 0);
                }
                images.push(Image {
                    name,
                    lba: part.first_lba as u32,
                    bytes,
                });
            }
        }
        Ok(images)
    }
}

pub(crate) fn prepare<'a>(data: &'a [u8], update: &Update, gpt: &Gpt) -> Result<Vec<Image<'a>>> {
    let package = parse(data, update.model())?;
    update.verify_devinfo(&read_devinfo(package.system)?)?;
    partition(gpt, package.layout, "misc")?;
    if update.is_limited() {
        let userdata = crate::firmware::partition(gpt, "userdata")?;
        let expected = format!("-@0x{:08X}(userdata:grow)", userdata.first_lba);
        ensure!(
            package.layout.split(',').any(|entry| entry == expected),
            "разметка userdata в GPT не совпадает с прошивкой"
        );
    }
    package.images(update, gpt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jb_core::firmware::{BootSlot, FirmwareInfo};
    use jb_core::ota::BootPriorities::{Preserve, RestorePriorities};
    use jb_core::ota::Package as Stock;

    fn gpt() -> Gpt {
        Gpt::parse(&crate::common::synth_gpt(&[
            ("misc", 24576, 2048),
            ("boot_a", 26624, 32976),
            ("boot_b", 59600, 32976),
            ("system_a", 92576, 88064),
            ("system_b", 180640, 88064),
            ("vbmeta_a", 268704, 2048),
            ("vbmeta_b", 270752, 2048),
            ("userdata", 280992, 166463),
        ]))
        .unwrap()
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
        let layout = b"CMDLINE:mtdparts=rk29xxnand:\
            0x000080D0@0x00006800(boot_a),0x000080D0@0x0000E8D0(boot_b),\
            0x00015800@0x000169A0(system_a),0x00015800@0x0002C1A0(system_b),\
            0x00000800@0x000419A0(vbmeta_a),0x00000800@0x000421A0(vbmeta_b)\n";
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
    fn ordinary_ota_validates_and_writes_only_the_active_slot() {
        let data = sample();
        let package = parse(&data, Model::Capsula).unwrap();
        let update = Update::new(
            Model::Capsula,
            FirmwareInfo {
                active_slot: BootSlot::B,
                platform: "Capsule-14".into(),
                fw_version: "41.4".into(),
            },
        )
        .unwrap();
        let mut table = gpt();
        table.entries.retain(|e| e.name != "boot_a");
        let plan = package.images(&update, &table).unwrap();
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
        table
            .entries
            .iter_mut()
            .find(|e| e.name == "vbmeta_b")
            .unwrap()
            .first_lba += 1;
        assert!(package.images(&update, &table).is_err());
    }

    #[test]
    fn firstgen_requires_both_complete_slots_before_writing_either() {
        let data = sample();
        let package = parse(&data, Model::Capsula).unwrap();
        let a = [("system_a", 92576), ("boot_a", 26624), ("vbmeta_a", 268704)];
        let b = [
            ("system_b", 180640),
            ("boot_b", 59600),
            ("vbmeta_b", 270752),
        ];
        for boot in [Preserve, RestorePriorities] {
            let update = Update::limited(Model::Capsula, boot).unwrap();
            let images = package.images(&update, &gpt()).unwrap();
            let expected = [b, a].concat();
            assert_eq!(
                images
                    .iter()
                    .map(|img| (img.name, img.lba))
                    .collect::<Vec<_>>(),
                expected
            );
            for (name, _) in expected {
                let mut table = gpt();
                table.entries.retain(|e| e.name != name);
                assert!(package.images(&update, &table).is_err(), "{name}");
            }
        }
    }

    #[test]
    #[ignore = "requires the local Capsule-14 OTA in CAPSULA_TEST_RK_OTA_DIR"]
    fn real_firstgen_rkfw() {
        let dir = std::path::PathBuf::from(std::env::var_os("CAPSULA_TEST_RK_OTA_DIR").unwrap());
        let file = std::fs::File::open(dir.join("Capsule-14-44.90.bin")).unwrap();
        let data = Stock::new(Model::Capsula, "Capsule-14")
            .unwrap()
            .receive(file, &|_| {})
            .unwrap();
        let package = parse(&data, Model::Capsula).unwrap();
        for boot in [Preserve, RestorePriorities] {
            let update = Update::limited(Model::Capsula, boot).unwrap();
            let images = prepare(&data, &update, &gpt()).unwrap();
            assert_eq!(images.len(), 6);
            assert_eq!(images[0].name, "system_b");
            assert_eq!(images[3].name, "system_a");
            for [system, boot, vbmeta] in images.as_chunks::<3>().0 {
                assert_eq!(system.bytes, package.system);
                assert_eq!(boot.bytes, package.boot);
                assert_eq!(&vbmeta.bytes[..package.vbmeta.len()], package.vbmeta);
                assert_eq!(vbmeta.bytes.len(), 11 * 512);
            }
        }
    }

    #[test]
    #[ignore = "requires the local Prestigio OTA in CAPSULA_TEST_RK_OTA_DIR"]
    fn real_prestigio_rkfw() {
        use squinter::squashfs::SquashFS;
        use std::io::{Cursor, Read};

        let dir = std::path::PathBuf::from(std::env::var_os("CAPSULA_TEST_RK_OTA_DIR").unwrap());
        let file =
            std::fs::File::open(dir.join("prestigio-smartvoice-1-29.13.4-prod.bin")).unwrap();
        let model = Model::PrestigioSmartvoice;
        let stock = Stock::new(model, "prestigio-smartvoice-1").unwrap();
        let data = stock.receive(file, &|_| {}).unwrap();
        let package = parse(&data, model).unwrap();
        let update = Update::limited(model, Preserve).unwrap();
        let images = prepare(&data, &update, &gpt()).unwrap();
        assert_eq!(
            images.iter().map(|image| image.name).collect::<Vec<_>>(),
            [
                "system_b", "boot_b", "vbmeta_b", "system_a", "boot_a", "vbmeta_a"
            ]
        );
        for [system, boot, vbmeta] in images.as_chunks::<3>().0 {
            assert_eq!(system.bytes, package.system);
            assert_eq!(boot.bytes, package.boot);
            assert_eq!(&vbmeta.bytes[..package.vbmeta.len()], package.vbmeta);
        }
        let wrong = Update::limited(Model::Capsula, Preserve).unwrap();
        assert!(prepare(&data, &wrong, &gpt()).is_err());

        // rcS expands the script list before the overlay is mounted. A
        // replacement must already have a name in the stock root filesystem.
        let mut fs = SquashFS::new(Cursor::new(package.system)).unwrap();
        let scripts: Vec<_> = fs
            .read_dir("/etc/init.d")
            .unwrap()
            .map(|e| e.file_name())
            .collect();
        assert!(!scripts.iter().any(|name| name == "S50usbdevice"));
        for (name, expected) in [
            ("rcS", "/etc/init.d/S??*"),
            ("S23overlayfs.sh", "do_overlay_mount /data/overlay"),
            ("S25fwlabel.sh", "/etc/fwlabel"),
            ("S41wpa_supplicant", "-i wlan0 -c /etc/wpa_supplicant.conf"),
            ("S97voice-agent.sh", "voice-agent.sh"),
            ("S98selfcheck.sh", "rkboot_control now"),
        ] {
            let mut script = String::new();
            fs.open_file(format!("/etc/init.d/{name}"))
                .unwrap()
                .read_to_string(&mut script)
                .unwrap();
            assert!(script.contains(expected), "{name}");
        }
    }

    #[test]
    fn rejects_truncated_misnamed_or_overlapping_rkaf_entries() {
        let data = sample();
        assert!(parse(&data, Model::PrestigioSmartvoice).is_err());
        for end in [0, 40, 128, 256, data.len() - 1] {
            assert!(parse(&data[..end], Model::Capsula).is_err());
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
            assert!(parse(&bad, Model::Capsula).is_err());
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
            let images = prepare(&data, &update, &gpt()).unwrap();
            assert_eq!(images[2].bytes.len(), 11 * 512);
        }
    }
}
