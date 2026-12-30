//! Rockchip backup and flash operations on a scripted USB loader.

mod common;
#[path = "common/script.rs"]
mod script;

use common::synth_gpt;
use jb_core::backup_store::file_sha256;
use jb_core::config::Config;
use jb_core::progress::Progress;
use jb_rockchip::backup::{CHUNK_SECTORS, GUARD_LBA, backup};
use jb_rockchip::flash::{write_partition, write_verified};
use jb_rockchip::gpt::Gpt;
use rockusb::loader::opcode;
use script::{LIMIT_ADDR, READ_LIMIT, Script};
use std::cell::RefCell;
use std::fs;

const CHUNK_BYTES: usize = CHUNK_SECTORS as usize * 512;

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
    let bytes = RefCell::new(Vec::new());
    let images = backup(
        &mut usb.session(),
        Config::embedded(),
        out,
        &|ev| {
            if let Progress::TransferProgress { done, total, .. } = ev {
                bytes.borrow_mut().push((done, total));
            }
        },
        false,
    )
    .unwrap();
    let total = CHUNK_BYTES as u64 + 3 * 512;
    assert_eq!(
        bytes.into_inner(),
        [(512, 512), (CHUNK_BYTES as u64, total), (total, total)]
    );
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
    assert_eq!(images.len(), 2);
    for image in &images {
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
fn restricted_loader_cannot_begin_a_capture() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("capture");
    // No USB commands are scripted, even a single probe would fail.
    let error = backup(
        &mut Script::default().session(),
        Config::embedded(),
        &out,
        &|ev| panic!("unexpected {ev:?}"),
        true,
    )
    .unwrap_err();
    assert!(matches!(error, rockusb::Error::WrongMode(_)), "{error}");
    assert!(!out.exists());
}

#[test]
fn failure_on_the_last_partition_never_returns_a_subset() {
    let mut usb = Script::default();
    usb.flash_info();
    usb.limit(READ_LIMIT);
    usb.read_lba(GUARD_LBA, vec![0x11; 512]);
    usb.read_lba(1, synth_gpt(&[("uboot", 512, 1), ("userdata", 65537, 1)]));
    usb.read_lba(0x40, vec![7; 2048]);
    usb.read_lba(512, vec![1; 512]);
    usb.read_lba(65537, vec![0xcc; 512]);

    let dir = tempfile::tempdir().unwrap();
    let error = backup(
        &mut usb.session(),
        Config::embedded(),
        dir.path(),
        &|_| {},
        false,
    )
    .unwrap_err();
    assert!(matches!(error, rockusb::Error::WrongMode(_)), "{error}");
    assert!(dir.path().join("01_uboot.img").is_file());
    assert!(!dir.path().join("backup.json").exists());
}

#[test]
fn userdata_writes_exact_bytes_then_verifies_each_chunk() {
    let len = CHUNK_BYTES + 3 * 512;
    let gpt = Gpt::parse(&synth_gpt(&[("userdata", 512, (len / 512) as u64)])).unwrap();
    let image = vec![0x71; len];
    let mut usb = Script::default();
    for op in [opcode::WRITE_LBA, opcode::READ_LBA] {
        usb.transfer(op, 512, vec![0x71; CHUNK_BYTES]);
        usb.transfer(op, 512 + CHUNK_SECTORS, vec![0x71; 3 * 512]);
    }
    let events = RefCell::new(Vec::new());
    write_partition(
        &mut usb.session(),
        &gpt.entries[0],
        &image,
        false,
        &|event| events.borrow_mut().push(event),
    )
    .unwrap();
    assert!(matches!(events.into_inner().as_slice(), [
        Progress::WriteStarted { .. },
        Progress::TransferStart { bytes, .. },
        Progress::TransferProgress { done: first, .. },
        Progress::TransferProgress { done, .. },
        Progress::TransferDone { .. },
        Progress::VerifyStarted { .. },
        Progress::TransferStart { bytes: verify, .. },
        Progress::TransferProgress { done: checked, .. },
        Progress::TransferProgress { done: last, .. },
        Progress::TransferDone { .. },
        Progress::Verified { name },
    ] if name == "userdata" && *bytes == len as u64 && *first == CHUNK_BYTES as u64 && *done == *bytes
        && verify == bytes && checked == first && last == done));
}

#[test]
fn invalid_images_are_rejected_before_usb_writes() {
    let mut usb = Script::default().session();
    let gpt = Gpt::parse(&synth_gpt(&[("userdata", 512, 2)])).unwrap();
    let part = &gpt.entries[0];
    let reject = |event| panic!("invalid image reached {event:?}");
    for result in [
        write_partition(&mut usb, part, &[0; 512], false, &reject),
        write_partition(&mut usb, part, &[0; 1536], true, &reject),
        write_verified(&mut usb, 1, "gpt", &[], false, &reject),
        write_verified(&mut usb, 1, "gpt", &[0; 513], false, &reject),
        write_verified(&mut usb, u32::MAX, "idblock", &[0; 1024], false, &reject),
    ] {
        assert!(
            matches!(result, Err(rockusb::Error::Loader(_))),
            "{result:?}"
        );
    }
}

#[test]
fn restricted_loader_checks_the_readable_prefix_and_reports_the_remainder() {
    for (lba, read, complete) in [
        (GUARD_LBA - 2, 1024, true),
        (GUARD_LBA - 1, 512, false),
        (GUARD_LBA, 0, false),
    ] {
        let mut usb = Script::default();
        usb.transfer(opcode::WRITE_LBA, lba, vec![0x81; 1024]);
        if read > 0 {
            usb.read_lba(lba, vec![0x81; read]);
        }
        let events = RefCell::new(Vec::new());
        write_verified(
            &mut usb.session(),
            lba,
            "data",
            &[0x81; 1024],
            true,
            &|ev| events.borrow_mut().push(ev),
        )
        .unwrap();
        let events = events.into_inner();
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e, Progress::VerifyStarted { .. })),
            read > 0
        );
        assert_eq!(
            matches!(events.last(), Some(Progress::Verified { .. })),
            complete
        );
        assert_eq!(
            matches!(events.last(), Some(Progress::Unverified { .. })),
            !complete
        );
    }
}

#[test]
fn a_failed_readback_is_never_an_unverified_success() {
    for returned in [Some(vec![0x12; 512]), None] {
        let mut usb = Script::default();
        usb.transfer(opcode::WRITE_LBA, 512, vec![0x71; 512]);
        if let Some(bytes) = returned {
            usb.read_lba(512, bytes);
        }
        let result = write_verified(
            &mut usb.session(),
            512,
            "boot_b",
            &[0x71; 512],
            false,
            &|ev| {
                assert!(!matches!(
                    ev,
                    Progress::Unverified { .. } | Progress::Verified { .. }
                ));
            },
        );
        assert!(result.is_err());
    }
}
