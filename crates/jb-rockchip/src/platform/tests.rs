use super::*;
use crate::backup::GUARD_LBA;
use crate::common::synth_gpt;
use crate::session::Bus;
use jb_core::backup::InvalidBackup;
use jb_core::backup_store::{file_sha256, image_name};
use jb_core::progress::Progress;
use rockusb::DeviceMode;
use rockusb::loader::opcode;
use std::cell::RefCell;
use std::fs;

#[path = "../../tests/common/script.rs"]
mod script;
use script::{LIMIT_ADDR, READ_LIMIT, Script};

#[path = "../../tests/common/bus.rs"]
mod bus;
use bus::{FakeBus, signature_steps, stock_probe_steps, synth_loader};

const REVISION_ZERO: &str = "01009EB3613ABD80";

#[test]
fn restricted_speakers_require_consent_before_opening_the_stock_loader() {
    let gift = "e5fe5a07c23ce39a";
    for (model, serial) in [
        (Model::Capsula, gift),
        (Model::PrestigioSmartvoice, gift),
        (Model::PrestigioSmartvoice, REVISION_ZERO),
        (Model::PrestigioSmartvoice, "01139EB3613ABD80"),
    ] {
        let mut platform = Rockchip::new(model);
        assert_eq!(
            platform.backup_format().ok().map(|format| format.model),
            (model == Model::Capsula).then_some(model)
        );
        let mut initial = FakeBus::new(vec![Some(DeviceMode::Loader)], serial);
        let Err(ConnectError::Attention { notice }) =
            platform.connect_once(&mut initial, &synth_loader(), None, &|_| {})
        else {
            panic!("no compatibility notice for {model:?}, {serial}")
        };
        assert!(initial.opened.is_empty());
        assert!(notice[0].contains(model.label()));
        assert!(!notice.iter().any(|line| line.contains("Recovery")));
        let mut bus = FakeBus::new(vec![Some(DeviceMode::Loader)], serial)
            .with_loader(vec![stock_probe_steps()]);
        let id = platform
            .connect_once(&mut bus, &synth_loader(), None, &|_| {})
            .unwrap()
            .identity;
        assert_eq!(id.model, model);
        assert_eq!(id.serial, serial);
        assert_eq!(id.firstgen, model == Model::Capsula);
        assert!(id.restricted_loader);
        assert_eq!(bus.opened, [DeviceMode::Loader]);
    }
}

#[test]
fn switching_prestigio_speakers_requires_new_consent() {
    let mut platform = Rockchip::new(Model::PrestigioSmartvoice);
    let mut initial = FakeBus::new(vec![Some(DeviceMode::Loader)], REVISION_ZERO);
    assert!(matches!(
        platform.connect_once(&mut initial, &synth_loader(), None, &|_| {}),
        Err(ConnectError::Attention { .. })
    ));
    let other = "01139EB3613ABD80";
    let mut bus = FakeBus::new(vec![Some(DeviceMode::Loader); 2], other)
        .with_loader(vec![stock_probe_steps()]);
    bus.serials.push_back(other.into());
    assert!(matches!(
        platform.connect_once(&mut bus, &synth_loader(), None, &|_| {}),
        Err(ConnectError::Attention { .. })
    ));
    assert_eq!(platform.stock_serial.as_deref(), Some(other));
}

#[test]
fn rejected_usbplug_requests_reentry_then_identifies_the_same_stock_loader() {
    let loader = synth_loader();
    // Fail either transfer, or complete both and time out waiting for UsbPlug.
    for (serial, stages_sent) in [
        (REVISION_ZERO, 0),
        ("01019EB3613ABD80", 1),
        ("01099EB3613ABD80", 2),
    ] {
        let mut platform = Rockchip::default();
        let mut bus = FakeBus::regular(serial);
        bus.maskrom_scenario.truncate(stages_sent);
        bus.wait_mode_results.push_back(true); // MaskROM
        if stages_sent == 2 {
            bus.wait_mode_results.push_back(false); // UsbPlug
        }
        let Err(ConnectError::Attention { notice }) =
            platform.connect_once(&mut bus, &loader, None, &|_| {})
        else {
            panic!("expected a prompt after {stages_sent} stages for {serial}");
        };
        assert!(notice.iter().any(|line| line.contains("Recovery")));
        assert!(bus.loader_scenarios.is_empty());
        assert!(bus.maskrom_scenario.is_empty());
        assert!(bus.wait_mode_results.is_empty());

        // After consent the only allowed USB command is a stock-loader probe.
        let mut reentry = FakeBus::new(vec![Some(DeviceMode::Loader)], serial)
            .with_loader(vec![stock_probe_steps()]);
        let id = platform
            .connect_once(&mut reentry, &loader, None, &|_| {})
            .unwrap()
            .identity;
        assert_eq!(id.serial, serial);
        assert!(id.restricted_loader);
        assert!(!id.firstgen);
        assert_eq!(id.model.limited_platform(), Some("Capsule-14"));
        assert!(reentry.loader_scenarios.is_empty());
    }
}

#[test]
fn other_serials_do_not_enter_limited_compatibility_after_a_failed_start() {
    for serial in ["01130100613ABD80", "00109EB3613ABD80"] {
        let mut platform = Rockchip::default();
        let mut bus = FakeBus::regular(serial);
        bus.maskrom_scenario.clear();
        assert!(matches!(
            platform.connect_once(&mut bus, &synth_loader(), None, &|_| {}),
            Err(ConnectError::Fatal(_))
        ));
        assert!(!platform.stock_loader_only());
    }
}

#[test]
fn revision_zero_keeps_full_access_after_an_unrelated_connection_error() {
    let loader = synth_loader();
    let mut platform = Rockchip::default();
    let mut bus = FakeBus::regular(REVISION_ZERO);
    bus.wait_mode_results.push_back(false); // MaskROM itself never appeared
    assert!(matches!(
        platform.connect_once(&mut bus, &loader, None, &|_| {}),
        Err(ConnectError::Fatal(_))
    ));
    let mut retry = FakeBus::regular(REVISION_ZERO);
    retry.loader_scenarios.push_back(signature_steps(None));
    let id = platform
        .connect_once(&mut retry, &loader, None, &|_| {})
        .unwrap()
        .identity;
    assert!(!id.firstgen && !id.restricted_loader);
    assert!(retry.loader_scenarios.is_empty());
}

#[test]
fn another_revision_zero_speaker_does_not_inherit_the_rejected_loader() {
    let loader = synth_loader();
    let mut platform = Rockchip::default();
    let mut bus = FakeBus::regular(REVISION_ZERO);
    bus.maskrom_scenario.clear();
    assert!(matches!(
        platform.connect_once(&mut bus, &loader, None, &|_| {}),
        Err(ConnectError::Attention { .. })
    ));
    let other = "01009EB3613ABD81";
    let mut reentry = FakeBus::regular(other);
    // First the serial check, then a fresh attempt for the new speaker.
    reentry.polls.push_back(Some(DeviceMode::Loader));
    reentry.serials.push_back(other.into());
    reentry.loader_scenarios.push_front(stock_probe_steps());
    reentry.loader_scenarios.push_back(signature_steps(None));
    let id = platform
        .connect_once(&mut reentry, &loader, None, &|_| {})
        .unwrap()
        .identity;
    assert_eq!(id.serial, other);
    assert!(!id.firstgen && !id.restricted_loader);
    assert!(reentry.loader_scenarios.is_empty());
}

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

fn ab_sector(a: [u8; 3], b: [u8; 3]) -> Vec<u8> {
    let mut sector = vec![0x5a; 512];
    sector[..32].copy_from_slice(&crate::firmware::tests::misc(a, b)[2048..]);
    sector
}

#[test]
fn firstgen_planning_reads_only_gpt_and_the_ab_sector() {
    let raw = synth_gpt(&[
        ("misc", 24576, 2048),
        ("boot_a", 26624, 32976),
        ("boot_b", 59600, 32976),
        ("system_a", 92576, 88064),
        ("system_b", 180640, 88064),
    ]);
    use BootPriorities::{Preserve, RestorePriorities};
    for (a, b, expected) in [
        (15, 14, Preserve),
        (14, 15, Preserve),
        (7, 7, Preserve),
        (0, 0, RestorePriorities),
    ] {
        let mut usb = Script::default();
        usb.read_lba(1, raw.clone());
        usb.read_lba(24580, ab_sector([a, 0, 0], [b, 0, 0]));
        // Any probe of a boot or system partition is an unexpected USB command.
        let (_, boot) = read_boot_priorities(&mut usb.session(), &|_| {}).unwrap();
        assert_eq!(boot, expected);
    }
}

#[test]
fn ordinary_update_still_refuses_a_changed_active_slot() {
    let raw = synth_gpt(&[("misc", 24576, 2048)]);
    let gpt = crate::gpt::Gpt::parse(&raw).unwrap();
    let update = Update::new(
        Model::Capsula,
        FirmwareInfo {
            active_slot: jb_core::firmware::BootSlot::A,
            platform: "Capsule-14".into(),
            fw_version: "41.4".into(),
        },
    )
    .unwrap();
    let mut usb = Script::default();
    usb.ready_to_verify(false, false);
    usb.read_lba(1, raw);
    let mut misc = crate::firmware::tests::misc([14, 0, 1], [15, 0, 1]);
    misc.resize(5 * 512, 0);
    usb.read_lba(24576, misc);
    let error = write_update(&mut usb.session(), &gpt, &update, &[], &|_| {}).unwrap_err();
    assert!(error.to_string().contains("активный слот изменился"));
}

#[test]
fn restricted_update_rechecks_misc_and_verifies_readable_bytes_of_both_slots() {
    let raw = synth_gpt(&[
        ("misc", 256, 5),
        ("boot_a", 512, 2),
        ("boot_b", 65535, 2),
        ("system_b", 65537, 1),
        ("vbmeta_b", 65538, 1),
        ("system_a", 65539, 1),
        ("vbmeta_a", 65540, 1),
    ]);
    let gpt = crate::gpt::Gpt::parse(&raw).unwrap();
    let images = [
        ("system_b", 65537, vec![1; 512]),
        ("boot_b", 65535, vec![2; 1024]),
        ("vbmeta_b", 65538, vec![3; 512]),
        ("system_a", 65539, vec![1; 512]),
        ("boot_a", 512, vec![2; 1024]),
        ("vbmeta_a", 65540, vec![3; 512]),
    ]
    .map(|(name, lba, bytes)| crate::rkfw::Image {
        name,
        lba,
        bytes: bytes.into(),
    });
    use BootPriorities::{Preserve, RestorePriorities};
    for (boot, a, b, changed) in [
        (Preserve, 0, 0, true),
        (RestorePriorities, 0, 1, true),
        (Preserve, 14, 14, false),
        (Preserve, 0, 15, false),
        (RestorePriorities, 0, 0, false),
    ] {
        let update = Update::limited(Model::Capsula, boot).unwrap();
        let mut usb = Script::default();
        usb.read_lba(1, raw.clone());
        usb.read_lba(260, ab_sector([a, 0, 0], [b, 0, 0]));
        if !changed {
            usb.transfer(opcode::WRITE_LBA, 65537, vec![1; 512]);
            usb.transfer(opcode::WRITE_LBA, 65535, vec![2; 1024]);
            usb.read_lba(65535, vec![2; 512]);
            usb.transfer(opcode::WRITE_LBA, 65538, vec![3; 512]);
            usb.transfer(opcode::WRITE_LBA, 65539, vec![1; 512]);
            usb.transfer(opcode::WRITE_LBA, 512, vec![2; 1024]);
            usb.read_lba(512, vec![2; 1024]);
            usb.transfer(opcode::WRITE_LBA, 65540, vec![3; 512]);
        }
        let verified = RefCell::new(Vec::new());
        let unchecked = RefCell::new(Vec::new());
        let result = write_update(&mut usb.session(), &gpt, &update, &images, &|ev| match ev {
            Progress::WriteStarted { .. } => assert!(!changed),
            Progress::Unverified { name } => unchecked.borrow_mut().push(name),
            Progress::Verified { name } => verified.borrow_mut().push(name),
            _ => {}
        });
        if changed {
            assert!(result.unwrap_err().to_string().contains("изменился план"));
        } else {
            result.unwrap();
            assert_eq!(verified.into_inner(), ["boot_a"]);
            assert_eq!(
                unchecked.into_inner(),
                ["system_b", "boot_b", "vbmeta_b", "system_a", "vbmeta_a"]
            );
        }
    }
}

#[test]
fn firstgen_repair_writes_and_verifies_exactly_one_misc_sector() {
    let raw = synth_gpt(&[("misc", 24576, 2048)]);
    let gpt = crate::gpt::Gpt::parse(&raw).unwrap();
    for mismatch in [false, true] {
        let mut usb = Script::default();
        usb.read_lba(1, raw.clone());
        usb.read_lba(24580, ab_sector([0; 3], [0; 3]));
        let mut expected = ab_sector([15, 7, 0], [14, 7, 0]);
        usb.transfer(opcode::WRITE_LBA, 24580, expected.clone());
        if mismatch {
            expected[511] ^= 1;
        }
        usb.read_lba(24580, expected);
        let verified = std::cell::Cell::new(false);
        let result = write_firstgen_priorities(&mut usb.session(), &gpt, &|ev| match ev {
            Progress::Verified { name } => {
                assert_eq!(name, "misc");
                verified.set(true);
            }
            Progress::Unverified { .. } => panic!("misc must be fully readable"),
            _ => {}
        });
        assert_eq!(result.is_ok(), !mismatch);
        assert_eq!(verified.get(), !mismatch);
    }
}

#[test]
fn firstgen_repair_rechecks_gpt_and_raw_priorities_before_the_final_write() {
    let raw = synth_gpt(&[("misc", 24576, 2048)]);
    let gpt = crate::gpt::Gpt::parse(&raw).unwrap();
    let mut invalid = ab_sector([0; 3], [0; 3]);
    invalid[28] ^= 1;
    for sector in [None, Some(invalid), Some(ab_sector([0; 3], [1, 0, 0]))] {
        let mut usb = Script::default();
        if let Some(bytes) = sector {
            usb.read_lba(1, raw.clone());
            usb.read_lba(24580, bytes);
        } else {
            usb.read_lba(1, synth_gpt(&[("misc", 24577, 2048)]));
        }
        let result = write_firstgen_priorities(&mut usb.session(), &gpt, &|ev| {
            panic!("unexpected write {ev:?}")
        });
        assert!(result.is_err());
    }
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
