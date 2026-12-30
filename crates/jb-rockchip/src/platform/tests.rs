use super::*;
use crate::backup::GUARD_LBA;
use crate::common::synth_gpt;
use jb_core::backup::InvalidBackup;
use jb_core::backup_store::{file_sha256, image_name};
use jb_core::progress::Progress;
use rockusb::loader::opcode;
use std::cell::RefCell;
use std::fs;

#[path = "../../tests/common/script.rs"]
mod script;
use script::{LIMIT_ADDR, READ_LIMIT, Script};

const LAYOUT: [(&str, u64, u64); 7] = [
    ("uboot", 128, 1),
    ("misc", 256, 1),
    ("boot_a", 512, 1),
    ("boot_b", 1024, 1),
    ("system_a", 65536, 1),
    ("system_b", 65537, 1),
    ("userdata", 65540, 1),
];

/// A complete capture with misc before the system and boot images.
fn capture(root: &Path) -> catalog::BackupEntry {
    let dir = root.join("TEST");
    fs::create_dir(&dir).unwrap();
    let raw = synth_gpt(&LAYOUT);
    let gpt = crate::gpt::Gpt::parse(&raw).unwrap();
    fs::write(dir.join(".gpt.bin"), raw).unwrap();
    fs::write(dir.join("partition_table.tsv"), gpt.to_tsv()).unwrap();
    fs::write(dir.join("serial.txt"), "TEST").unwrap();
    fs::write(dir.join("idblock.bin"), [8; 4 * 512]).unwrap();
    let mut images = vec![];
    for (idx, &(name, _, _)) in LAYOUT.iter().enumerate() {
        let file = image_name(idx as u32 + 1, name);
        fs::write(dir.join(&file), [idx as u8 + 1; 512]).unwrap();
        images.push(catalog::ImageEntry {
            partition: name.into(),
            sha256: file_sha256(&dir.join(&file)).unwrap(),
            file,
            size: 512,
            complete: true,
        });
    }
    Rockchip::seal_backup(&dir, images).unwrap();
    FORMAT.verified_existing(root, "TEST").unwrap()
}

impl Script {
    fn ready_to_verify(&mut self, fresh: bool, failed: bool) {
        self.flash_info();
        if fresh {
            self.limit(GUARD_LBA);
            self.transfer(
                opcode::WRITE_SDRAM,
                LIMIT_ADDR,
                READ_LIMIT.to_le_bytes().to_vec(),
            );
        }
        self.limit(READ_LIMIT);
        self.read_lba(GUARD_LBA, vec![if failed { 0xcc } else { 0x11 }; 512]);
    }
}

#[test]
fn flash_refuses_a_moved_partition_even_if_the_size_is_unchanged() {
    let expected = crate::gpt::Gpt::parse(&synth_gpt(&LAYOUT)).unwrap();
    let mut moved = LAYOUT;
    moved[5].1 += 1;
    let mut usb = Script::default();
    usb.read_lba(1, synth_gpt(&LAYOUT));
    usb.read_lba(1, synth_gpt(&moved));
    let mut session = usb.session();
    recheck_gpt(&mut session, &expected).unwrap();
    assert!(recheck_gpt(&mut session, &expected).is_err());
}

#[test]
fn full_restore_is_independent_of_firmware_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let entry = capture(tmp.path());
    for fresh in [true, false] {
        let mut usb = Script::default();
        usb.read_lba(1, synth_gpt(&LAYOUT));
        usb.ready_to_verify(fresh, false);
        let set = restore::plan(&mut usb.session(), false, entry.clone(), &|_| {}).unwrap();
        assert_eq!(set.entry.manifest, entry.manifest);
        assert_eq!(set.extra_bytes, 38 * 512);
    }
}

#[test]
fn restore_requires_all_images_and_full_readback_even_before_confirmation() {
    let tmp = tempfile::tempdir().unwrap();
    let entry = capture(tmp.path());
    let mut usb = Script::default().session();
    let reject = |ev| panic!("unexpected event {ev:?}");
    assert!(restore::plan(&mut usb, true, entry.clone(), &reject).is_err());
    let set = RestoreSet {
        entry: entry.clone(),
        note: "",
        extra_bytes: 0,
    };
    assert!(restore::write(&mut usb, true, &set, &reject).is_err());

    for missing in [true, false] {
        let mut source = entry.clone();
        let mut usb = Script::default();
        usb.read_lba(1, synth_gpt(&LAYOUT));
        if missing {
            source.manifest.images.retain(|i| i.partition != "system_b");
        } else {
            usb.ready_to_verify(false, true);
        }
        let error = restore::plan(&mut usb.session(), false, source, &|_| {})
            .err()
            .unwrap();
        assert_eq!(error.is::<InvalidBackup>(), missing, "{error:#}");
    }
}

#[test]
fn misc_is_last_and_requires_both_verified_slots() {
    for (idblock, corrupt) in [(true, false), (false, false), (true, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let mut entry = capture(tmp.path());
        if !idblock {
            // A legacy complete v2 backup can omit idblock. Ignore the
            // now unlisted file, even though it remains on disk.
            entry.manifest.extras.retain(|e| e.role != "idblock");
            catalog::publish(&entry.dir, entry.manifest).unwrap();
            entry = FORMAT.verified_existing(tmp.path(), "TEST").unwrap();
        }
        let gpt = synth_gpt(&LAYOUT);
        let mut usb = Script::default();
        for _ in 0..2 {
            usb.read_lba(1, gpt.clone());
            usb.ready_to_verify(false, false);
        }
        let mut expected = vec!["uboot", "boot_a", "boot_b", "system_a", "system_b"];
        for (lba, byte) in [(128, 1), (512, 3), (1024, 4), (65536, 5), (65537, 6)] {
            usb.transfer(opcode::WRITE_LBA, lba, vec![byte; 512]);
            let read = if corrupt && lba == 65537 { 0xff } else { byte };
            usb.read_lba(lba, vec![read; 512]);
        }
        if !corrupt {
            expected.push("userdata");
            usb.transfer(opcode::WRITE_LBA, 65540, vec![7; 512]);
            usb.read_lba(65540, vec![7; 512]);
            expected.push("gpt");
            usb.transfer(opcode::WRITE_LBA, 1, gpt.clone());
            usb.read_lba(1, gpt);
            if idblock {
                expected.push("idblock");
                usb.transfer(opcode::WRITE_LBA, 0x40, vec![8; 2048]);
                usb.read_lba(0x40, vec![8; 2048]);
            }
            expected.push("misc");
            usb.transfer(opcode::WRITE_LBA, 256, vec![2; 512]);
            usb.read_lba(256, vec![2; 512]);
        }
        let mut session = usb.session();
        let set = restore::plan(&mut session, false, entry, &|_| {}).unwrap();
        assert_eq!(set.extra_bytes, if idblock { 38 * 512 } else { 34 * 512 });
        let writes = RefCell::new(Vec::new());
        let result = restore::write(&mut session, false, &set, &|ev| match ev {
            Progress::WriteStarted { name } => writes.borrow_mut().push(name),
            Progress::Unverified { .. } => panic!("restore without verification"),
            _ => {}
        });
        if corrupt {
            assert!(format!("{:#}", result.unwrap_err()).contains("данные не совпадают"));
        } else {
            result.unwrap();
        }
        assert_eq!(writes.into_inner(), expected);
    }
}

#[test]
fn changed_layout_or_last_file_stops_before_writing() {
    for changed in [
        "layout",
        "readback",
        "07_userdata.img",
        ".gpt.bin",
        "idblock.bin",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let entry = capture(tmp.path());
        let mut usb = Script::default();
        usb.read_lba(1, synth_gpt(&LAYOUT));
        usb.ready_to_verify(false, false);
        let mut live = LAYOUT;
        if changed == "layout" {
            live[5].1 += 1;
        }
        usb.read_lba(1, synth_gpt(&live));
        usb.ready_to_verify(false, changed == "readback");
        let mut session = usb.session();
        let set = restore::plan(&mut session, false, entry, &|_| {}).unwrap();
        let changed_file = !matches!(changed, "layout" | "readback");
        if changed_file {
            let path = set.entry.dir.join(changed);
            let len = fs::metadata(&path).unwrap().len();
            fs::write(path, vec![0x33; len as usize]).unwrap();
        }
        let error = restore::write(&mut session, false, &set, &|ev| {
            assert!(!matches!(ev, Progress::WriteStarted { .. }));
        })
        .unwrap_err();
        assert_eq!(error.is::<InvalidBackup>(), changed_file, "{error:#}");
        assert_eq!(
            error.is::<jb_core::backup::IncompatibleLayout>(),
            changed == "layout"
        );
    }
}

#[test]
fn only_a_missing_device_requests_reconnection() {
    let lost = device_error(rockusb::Error::DeviceNotFound).context("чтение GPT");
    assert!(lost.is::<DeviceDisconnected>());
    let rejected = device_error(rockusb::Error::CommandFailed(1));
    assert!(!rejected.is::<DeviceDisconnected>());
}
