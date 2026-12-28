//! Rockchip backup and flash operations on a scripted USB loader.

mod common;

use common::synth_gpt;
use jb_core::backup_store::file_sha256;
use jb_core::config::Config;
use jb_core::progress::Progress;
use jb_core::scenario::RestoreItem;
use jb_rockchip::backup::{CHUNK_SECTORS, GUARD_LBA, backup};
use jb_rockchip::flash::{
    write_lba_image, write_partition_padded, write_restore_item, write_verified,
};
use jb_rockchip::gpt::Gpt;
use rockusb::loader::{LoaderSession, opcode};
use rockusb::mock::{MockTransport, Step, cbw, csw};
use std::cell::RefCell;
use std::fs;

const LIMIT_ADDR: u32 = 0x0334_3EC4;
const READ_LIMIT: u32 = 0x11000;
const CHUNK_BYTES: usize = CHUNK_SECTORS as usize * 512;

#[derive(Default)]
struct Script {
    steps: Vec<Step>,
    tag: u32,
}

impl Script {
    /// An exchange includes the command, data and matching status.
    /// SDRAM sizes are in bytes, LBA sizes in sectors.
    fn transfer(&mut self, op: u8, address: u32, data: Vec<u8>) {
        use opcode::*;
        let bytes = data.len() as u32;
        let (cmdlen, length, size) = match op {
            READ_FLASH_INFO | READ_FLASH_ID => (6, bytes, 0),
            READ_SDRAM | WRITE_SDRAM => (10, 0, bytes),
            READ_LBA | WRITE_LBA => (10, bytes, bytes / 512),
            _ => panic!("unexpected loader command {op:#x}"),
        };
        let read = !matches!(op, WRITE_SDRAM | WRITE_LBA);
        self.tag += 1;
        let tag = 0x5a5a0000 + self.tag;
        let cmd = cbw(tag, length, read, cmdlen, op, 0, address, size as u16);
        self.steps.extend([
            Step::BulkOut(cmd),
            if read {
                Step::BulkIn(data)
            } else {
                Step::BulkOut(data)
            },
            Step::BulkIn(csw(tag)),
        ]);
    }

    fn flash_info(&mut self) {
        let mut info = READ_LIMIT.to_le_bytes().to_vec();
        info.extend_from_slice(&[0x00, 0x01, 4, 40, 25, 0x98, 0]);
        self.transfer(opcode::READ_FLASH_INFO, 0, info);
        self.transfer(opcode::READ_FLASH_ID, 0, vec![0x2c, 0x64, 0x90, 0xa5, 0x76]);
    }

    fn limit(&mut self, value: u32) {
        self.transfer(opcode::READ_SDRAM, LIMIT_ADDR, value.to_le_bytes().to_vec());
    }

    fn read_lba(&mut self, sector: u32, data: Vec<u8>) {
        self.transfer(opcode::READ_LBA, sector, data);
    }

    fn session(self) -> LoaderSession<MockTransport> {
        LoaderSession::new(MockTransport::new(self.steps), 0x81, 0x02)
    }
}

#[test]
fn full_backup_patches_and_verifies_the_limit_and_hashes_whole_partitions() {
    let gpt = synth_gpt(&[
        ("misc", 512, 1),
        ("userdata", 513, CHUNK_SECTORS as u64 + 3),
    ]);
    let idblock = vec![0x42; 4 * 512];
    let mut usb = Script::default();
    usb.flash_info();
    usb.limit(0x10000);
    usb.transfer(
        opcode::WRITE_SDRAM,
        LIMIT_ADDR,
        READ_LIMIT.to_le_bytes().to_vec(),
    );
    usb.limit(READ_LIMIT);
    usb.read_lba(GUARD_LBA, vec![0xa5; 512]);
    usb.read_lba(1, gpt.clone());
    usb.read_lba(0x40, idblock.clone());
    usb.read_lba(512, vec![0x11; 512]);
    usb.read_lba(513, vec![0x22; CHUNK_BYTES]);
    usb.read_lba(513 + CHUNK_SECTORS, vec![0x33; 3 * 512]);

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path();
    let report = backup(&mut usb.session(), Config::embedded(), out, &|_| {}, false).unwrap();
    assert_eq!(report.read_limit_old, Some(0x10000));
    assert_eq!(report.sectors_total, READ_LIMIT as u64);
    assert!(report.skipped.is_empty());
    assert_eq!(fs::read(out.join(".gpt.bin")).unwrap(), gpt);
    assert_eq!(fs::read(out.join("idblock.bin")).unwrap(), idblock);
    assert_eq!(
        fs::read_to_string(out.join("partition_table.tsv")).unwrap(),
        format!("1\tmisc\t512\t1\n2\tuserdata\t513\t{}\n", CHUNK_SECTORS + 3)
    );
    let data = fs::read(out.join("02_userdata.img")).unwrap();
    assert!(data[..CHUNK_BYTES].iter().all(|&b| b == 0x22));
    assert_eq!(&data[CHUNK_BYTES..], &[0x33; 3 * 512]);
    assert_eq!(fs::read(out.join("01_misc.img")).unwrap(), [0x11; 512]);
    assert_eq!(report.images.len(), 2);
    for image in &report.images {
        let path = out.join(&image.file);
        assert!(image.complete);
        assert_eq!(image.sha256, file_sha256(&path).unwrap());
        assert_eq!(image.size, path.metadata().unwrap().len());
    }
}

#[test]
fn active_mask_stops_backup_before_creating_any_files() {
    let mut usb = Script::default();
    usb.flash_info();
    usb.limit(READ_LIMIT); // already patched, the guard still has to run
    usb.read_lba(GUARD_LBA, vec![0xcc; 512]);

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("capture");
    let err = backup(&mut usb.session(), Config::embedded(), &out, &|_| {}, false).unwrap_err();
    assert!(matches!(err, rockusb::Error::WrongMode(_)), "{err}");
    assert!(!out.exists());
}

#[test]
fn stock_loader_stops_at_boot_a_or_the_read_mask_whichever_comes_first() {
    let guard = GUARD_LBA as u64;
    for with_boot_a in [true, false] {
        let mut entries = vec![("low", 512, 3)];
        if with_boot_a {
            entries.extend([("boot_a", 1024, 1024), ("later", 2048, 1024)]);
        }
        entries.extend([("straddle", guard - 2, 4), ("high", guard + 16, 2)]);

        let mut usb = Script::default();
        usb.read_lba(1, synth_gpt(&entries));
        usb.read_lba(0x40, vec![0x42; 4 * 512]);
        usb.flash_info();
        usb.read_lba(512, vec![0x11; 3 * 512]);

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let report = backup(&mut usb.session(), Config::embedded(), out, &|_| {}, true).unwrap();
        assert_eq!(report.partitions, entries.len());
        assert_eq!(report.read_limit_old, None);
        let skipped: Vec<_> = entries[1..].iter().map(|e| e.0).collect();
        assert_eq!(report.skipped, skipped);
        assert_eq!(report.images.len(), 1);
        assert_eq!(report.images[0].partition, "low");
        assert!(report.images[0].complete);
        assert_eq!(fs::read(out.join("01_low.img")).unwrap(), [0x11; 3 * 512]);
        assert_eq!(fs::read(out.join("idblock.bin")).unwrap(), [0x42; 4 * 512]);
        for (i, name) in skipped.iter().enumerate() {
            assert!(!out.join(format!("{:02}_{name}.img", i + 2)).exists());
        }
    }
}

#[test]
fn write_partition_pads_the_tail_and_reports_each_chunk() {
    let total = CHUNK_SECTORS as u64 + 3;
    let gpt = Gpt::parse(&synth_gpt(&[("user", 512, total)])).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("user.img");
    fs::write(&img, b"payload!!").unwrap();

    let mut first = vec![0; CHUNK_BYTES];
    first[..9].copy_from_slice(b"payload!!");
    let mut usb = Script::default();
    usb.transfer(opcode::WRITE_LBA, 512, first);
    usb.transfer(opcode::WRITE_LBA, 512 + CHUNK_SECTORS, vec![0; 3 * 512]);

    let events = RefCell::new(Vec::new());
    write_partition_padded(&mut usb.session(), &gpt, "user", &img, &|ev| {
        events.borrow_mut().push(ev)
    })
    .unwrap();
    assert!(matches!(events.into_inner().as_slice(), [
        Progress::PartitionStart { sectors, .. },
        Progress::PartitionProgress { done: first, .. },
        Progress::PartitionProgress { done, .. },
        Progress::PartitionDone { .. },
    ] if *sectors == total && *first == CHUNK_SECTORS as u64 && *done == total));
}

#[test]
fn invalid_images_are_rejected_before_usb_writes() {
    let mut usb = Script::default().session(); // a transfer would fail with a USB error
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("large.img");
    fs::write(&image, [0; 513]).unwrap();
    let gpt = Gpt::parse(&synth_gpt(&[("user", 512, 1)])).unwrap();
    for result in [
        write_partition_padded(&mut usb, &gpt, "user", &image, &|_| {}),
        write_lba_image(&mut usb, 1, "gpt", &[0; 513], &|_| {}),
        write_lba_image(&mut usb, u32::MAX, "idblock", &[0; 1024], &|_| {}),
    ] {
        assert!(
            matches!(result, Err(rockusb::Error::Loader(_))),
            "{result:?}"
        );
    }
}

#[test]
fn restore_only_writes_the_verified_image() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("user.img");
    fs::write(&image, [0x11; 512]).unwrap();
    let item = RestoreItem {
        partition: "user".into(),
        sha256: file_sha256(&image).unwrap(),
        image,
        size: 512,
    };
    let gpt = Gpt::parse(&synth_gpt(&[("user", 512, 1)])).unwrap();
    let mut script = Script::default();
    script.transfer(opcode::WRITE_LBA, 512, vec![0x11; 512]);
    let mut usb = script.session();
    for size in [512, 256] {
        fs::write(&item.image, vec![0x22; size]).unwrap();
        let err = write_restore_item(&mut usb, &gpt, &item, &|_| {}).unwrap_err();
        assert!(matches!(err, rockusb::Error::Loader(_)), "{err}");
    }

    // Neither failed attempt should have consumed the first USB command.
    fs::write(&item.image, [0x11; 512]).unwrap();
    write_restore_item(&mut usb, &gpt, &item, &|_| {}).unwrap();
}

#[test]
fn firmware_readback_detects_corruption_after_a_successful_write() {
    for corrupt in [false, true] {
        let data = vec![0x71; 1024];
        let mut usb = Script::default();
        usb.transfer(opcode::WRITE_LBA, 59599, data.clone());
        let mut returned = data.clone();
        if corrupt {
            returned[1023] ^= 1;
        }
        usb.read_lba(59599, returned);
        let result = write_verified(&mut usb.session(), 59599, "boot_b", &data, &|_| {});
        assert_eq!(result.is_err(), corrupt);
    }
}
