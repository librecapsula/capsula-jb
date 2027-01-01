//! Capsula-mini-6 SWUpdate. The pinned CPIO contains a raw UBIFS volume,
//! not a UBI partition image. Keep the existing rootfs volume geometry.

use amlogic::{bbt::PEB_SIZE, nand::PAGE_SIZE};
use anyhow::{Context, Result, ensure};
use jb_core::firmware::BootSlot;
use jb_core::ota::Update;
use sha2::{Digest, Sha256};
use ubifs::ubi::{Dump, EcHeader, UBI_EC_HDR_SIZE, UBI_VID_DYNAMIC};
use ubifs::ubinize;

/// Consume one crc-format CPIO entry without extracting any paths. Both
/// the NUL-terminated name and the file data end on a four-byte boundary.
fn entry<'a>(input: &mut &'a [u8], name: &str) -> Result<&'a [u8]> {
    let header = input.get(..110).context("короткий заголовок CPIO")?;
    ensure!(
        header.starts_with(b"070702"),
        "ожидался CPIO с контрольными суммами"
    );
    let field = |i| -> Result<u32> {
        Ok(u32::from_str_radix(
            std::str::from_utf8(&header[i..i + 8])?,
            16,
        )?)
    };
    let len = field(54)? as usize;
    let namesize = field(94)? as usize;
    ensure!(
        namesize == name.len() + 1
            && input.get(110..110 + name.len()) == Some(name.as_bytes())
            && input.get(110 + name.len()) == Some(&0),
        "ожидался файл {name} в SWUpdate"
    );
    let start = (110 + namesize).next_multiple_of(4);
    let bytes = input
        .get(start..)
        .and_then(|b| b.get(..len))
        .with_context(|| format!("обрезан {name}"))?;
    let sum = bytes
        .iter()
        .fold(0u32, |sum, &x| sum.wrapping_add(x.into()));
    ensure!(sum == field(102)?, "не совпала сумма CPIO для {name}");
    *input = input
        .get((start + len).next_multiple_of(4)..)
        .context("обрезан архив CPIO")?;
    Ok(bytes)
}

fn parse(mut input: &[u8], slot: BootSlot) -> Result<(&[u8], &[u8])> {
    let manifest = std::str::from_utf8(entry(&mut input, "sw-description")?)?;
    ensure!(
        !entry(&mut input, "sw-description.sig")?.is_empty(),
        "отсутствует подпись SWUpdate"
    );
    let rootfs = entry(&mut input, "rootfs.ubifs")?;
    let boot = entry(&mut input, "boot.img")?;
    ensure!(
        entry(&mut input, "TRAILER!!!")?.is_empty() && input.iter().all(|&b| b == 0),
        "некорректный конец CPIO"
    );
    ensure!(
        boot.starts_with(b"ANDROID!") && rootfs.starts_with(b"\x31\x18\x10\x06"),
        "неверные образы SWUpdate"
    );

    // Only the two stock handlers for the selected slot are supported.
    // The pinned manifest also has a separate, unslotted images list.
    let section = match slot {
        BootSlot::A => "a: {",
        BootSlot::B => "b: {",
    };
    let images = manifest
        .split_once("slot: {")
        .and_then(|(_, s)| s.split_once(section))
        .and_then(|(_, s)| s.split_once("images: ("))
        .and_then(|(_, s)| s.split_once(");"))
        .context("нет описания слота в SWUpdate")?
        .0;
    let mut records = images.split("},");
    for (file, bytes, partition, handler) in [
        ("boot.img", boot, slot.boot_partition(), "flash"),
        ("rootfs.ubifs", rootfs, slot.system_partition(), "ubivol"),
    ] {
        let record = records.next().context("неполное описание SWUpdate")?;
        for (key, value) in [
            ("filename", file),
            ("mtdname", partition),
            ("type", handler),
            ("sha256", &hex::encode(Sha256::digest(bytes))),
        ] {
            let expected = format!("{key} = \"{value}\"");
            ensure!(
                record.lines().any(|line| line.trim() == expected),
                "SWUpdate: {file}, не совпало поле {key}"
            );
        }
    }
    ensure!(
        records.next().is_none() && images.contains("volume = \"rootfs\""),
        "неизвестная схема SWUpdate"
    );
    Ok((boot, rootfs))
}

/// Keep the live volume parameters for an eventual update without holding
/// a 64 MiB image while the user is on the settings screen.
pub(crate) struct Rootfs {
    pub size: usize,
    reserved: u64,
    ec: u64,
    image_seq: u32,
}

impl Rootfs {
    pub fn read(image: &[u8]) -> Result<Self> {
        let (geom, _) = ubinize::Options::new(PEB_SIZE, PAGE_SIZE).geometry()?;
        let old = Dump::parse(image, geom)?;
        ensure!(
            old.volumes() == [(0, "rootfs".into(), UBI_VID_DYNAMIC)]
                && old.vtbl[0].alignment == 1
                && old.vtbl[0].upd_marker == 0,
            "ожидался один целый динамический том rootfs"
        );
        Ok(Self {
            size: image.len(),
            reserved: u64::from(old.vtbl[0].reserved_pebs),
            ec: old.max_ec(),
            image_seq: old.image_seq().unwrap_or_default(),
        })
    }
}

fn wrap_rootfs(rootfs: &[u8], previous: &Rootfs) -> Result<Vec<u8>> {
    let mut opts = ubinize::Options::new(PEB_SIZE, PAGE_SIZE);
    let (geom, leb) = opts.geometry()?;
    let reserved = previous.reserved;
    let capacity = reserved * u64::from(leb);
    ensure!(
        rootfs.len().is_multiple_of(leb as usize)
            && rootfs.len() as u64 <= capacity
            && (reserved + 4) * u64::from(PEB_SIZE) <= previous.size as u64,
        "rootfs не помещается в том UBI"
    );
    ensure!(
        previous.ec < i32::MAX as u64,
        "исчерпан счётчик стираний UBI"
    );
    opts.ec = previous.ec + 1;
    opts.image_seq = previous.image_seq;
    let volume = ubinize::Volume {
        vol_type: ubinize::VolType::Dynamic,
        vol_id: 0,
        vol_name: "rootfs".into(),
        vol_alignment: 1,
        vol_flags: None,
        image: Some(rootfs.to_vec()),
        bytes: capacity,
    };
    let mut image = ubinize::build_image(&opts, &[volume])?;
    let used = image.len();
    ensure!(used <= previous.size, "слишком большой образ UBI");
    let header = EcHeader {
        ec: opts.ec,
        vid_hdr_offset: geom.vid_hdr_offset,
        data_offset: geom.data_offset,
        image_seq: opts.image_seq,
    }
    .to_bytes();
    image.resize(previous.size, 0xff);
    for block in image[used..].as_chunks_mut::<{ PEB_SIZE as usize }>().0 {
        block[..UBI_EC_HDR_SIZE].copy_from_slice(&header);
    }
    Ok(image)
}

pub(crate) struct Images {
    pub system: Vec<u8>,
    pub boot: Vec<u8>,
}

pub(crate) fn prepare(
    data: &[u8],
    update: &Update,
    previous: &Rootfs,
    boot_size: usize,
) -> Result<Images> {
    let slot = update
        .active_slot()
        .context("для обновления Мини нужен активный слот")?;
    let images = build(data, slot, previous, boot_size)?;
    update.verify_devinfo(&crate::firmware::read_devinfo(&images.system)?)?;
    Ok(images)
}

/// Stock 64 MiB rootfs volumes on the Mini reserve 468 LEBs (450 in
/// the pinned UBIFS). Recovery builds a new UBI independently of the old one.
pub(crate) fn stock_slot(
    data: &[u8],
    package: &jb_core::ota::Package,
    slot: BootSlot,
    system_size: usize,
    boot_size: usize,
) -> Result<Images> {
    let stock = Rootfs {
        size: system_size,
        reserved: 468,
        ec: 0,
        image_seq: 0,
    };
    let images = build(data, slot, &stock, boot_size)?;
    package.verify_devinfo(&crate::firmware::read_devinfo(&images.system)?)?;
    Ok(images)
}

fn build(data: &[u8], slot: BootSlot, previous: &Rootfs, boot_size: usize) -> Result<Images> {
    let (boot, rootfs) = parse(data, slot)?;
    ensure!(boot.len() <= boot_size, "образ boot больше раздела");
    let system = wrap_rootfs(rootfs, previous)?;
    let mut padded = vec![0xff; boot_size];
    padded[..boot.len()].copy_from_slice(boot);
    Ok(Images {
        system,
        boot: padded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jb_core::firmware::FirmwareInfo;
    use jb_core::model::Model;
    use ubifs::ubi::UbiGeometry;

    #[test]
    fn cpio_checks_lengths_name_crc_and_alignment() {
        let mut archive = [b'0'; 124];
        archive[..6].copy_from_slice(b"070702");
        archive[54..62].copy_from_slice(b"00000003");
        archive[94..102].copy_from_slice(b"00000005");
        archive[102..110].copy_from_slice(b"00000126");
        archive[110..120].copy_from_slice(b"boot\0\0abc\0");
        let mut input = &archive[..];
        assert_eq!(entry(&mut input, "boot").unwrap(), b"abc");
        assert_eq!(input, b"0000");
        assert!(entry(&mut &archive[..], "data").is_err());
        for len in [0, 109, 113, 118, 119] {
            assert!(entry(&mut &archive[..len], "boot").is_err());
        }
        archive[116] ^= 1;
        assert!(entry(&mut &archive[..], "boot").is_err());
        archive[54..62].copy_from_slice(b"FFFFFFFF");
        assert!(entry(&mut &archive[..], "boot").is_err());
    }

    fn previous(reserved: u64, pebs: usize) -> Vec<u8> {
        let mut options = ubinize::Options::new(131072, 2048);
        options.ec = 5;
        options.image_seq = 123;
        let volume = ubinize::Volume {
            vol_type: ubinize::VolType::Dynamic,
            vol_id: 0,
            vol_name: "rootfs".into(),
            vol_alignment: 1,
            vol_flags: None,
            image: None,
            bytes: 126976 * reserved,
        };
        let mut data = ubinize::build_image(&options, &[volume]).unwrap();
        data.resize(131072 * pebs, 0xff);
        data
    }

    #[test]
    fn raw_volume_is_wrapped_and_cannot_outgrow_the_original_partition() {
        let old = Rootfs::read(&previous(6, 12)).unwrap();
        let fs = vec![37; 126976 * 3];
        let image = wrap_rootfs(&fs, &old).unwrap();
        assert_eq!(image.len(), 12 * 131072);
        let dump = Dump::parse(&image, UbiGeometry::from_peb_size(131072, 2048)).unwrap();
        assert_eq!(dump.volumes(), [(0, "rootfs".into(), UBI_VID_DYNAMIC)]);
        assert_eq!(dump.max_ec(), 6);
        assert_eq!(dump.image_seq(), Some(123));
        assert_eq!(dump.vtbl[0].reserved_pebs, 6);
        assert_eq!(
            dump.volume_lebs(0)
                .into_iter()
                .flatten()
                .flatten()
                .collect::<Vec<_>>(),
            fs
        );
        assert!(wrap_rootfs(&vec![0; 7 * 126976], &old).is_err());
        assert!(wrap_rootfs(&fs[..fs.len() - 1], &old).is_err());
    }

    #[test]
    #[ignore = "downloads the stock Mini OTA from the VK CDN, no USB"]
    fn real_swupdate() -> Result<()> {
        let update = Update::new(
            Model::CapsulaMiniAmlogic,
            FirmwareInfo {
                active_slot: BootSlot::A,
                platform: "Capsula-mini-6".into(),
                fw_version: "41.4".into(),
            },
        )?;
        let data = update.download(&|_| {})?;
        let old = match std::env::var_os("CAPSULA_TEST_SYSTEM") {
            Some(path) => std::fs::read(path)?,
            None => previous(468, 512),
        };
        let images = prepare(&data, &update, &Rootfs::read(&old)?, 16 << 20)?;
        let (boot, rootfs) = parse(&data, BootSlot::B)?;
        assert_eq!(boot.len(), 6330880);
        assert!(images.boot.starts_with(boot));
        assert!(images.boot[boot.len()..].iter().all(|&b| b == 0xff));
        let dump = Dump::parse(&images.system, UbiGeometry::from_peb_size(131072, 2048))?;
        let lebs = dump.volume_lebs(0);
        assert_eq!(lebs.len(), 450);
        for (i, chunk) in rootfs.chunks(126976).enumerate() {
            assert!(lebs[i].as_deref() == Some(chunk));
        }
        Ok(())
    }
}
