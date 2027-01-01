use super::{Call::*, Device, catalog};
use anyhow::bail;
use jb_core::backup_catalog::{BackupEntry, ImageEntry, Status};
use jb_core::model::Model;
use jb_core::progress::{AdbStatus, Progress};
use jb_core::scenario::{DataAction, Params, RestoreSet, jailbreak, restore};

#[test]
fn flash_plan_matches_the_image_and_reboot_policy() {
    let patch = Params::default();
    let format = Params {
        format_userdata: true,
        ..Params::default()
    };
    let skip = Params {
        no_backup: true,
        ..Params::default()
    };
    let without_adb = Params {
        adbd: false,
        ..Params::default()
    };
    let format_without_backup = Params {
        no_backup: true,
        ..format.clone()
    };
    for (params, restricted_loader, fresh) in [
        (&patch, false, false),
        (&format, false, true),
        (&format_without_backup, true, true),
        (&format_without_backup, false, true),
        (&skip, false, false),
        (&without_adb, false, false),
    ] {
        let mut device = Device {
            restricted_loader,
            live_byte: 42,
            ..Device::default()
        };
        let trace = device.trace.clone();
        jailbreak(
            &mut device,
            params,
            &|_, backup| {
                assert_eq!(backup.is_none(), params.no_backup);
                trace.push(CheckFirmware);
                Ok(None)
            },
            &|plan| {
                trace.push(Confirm);
                assert!(plan.update.is_none());
                assert_eq!(
                    (
                        plan.size,
                        plan.data == DataAction::Format,
                        plan.backup.is_none()
                    ),
                    (4096, fresh, params.no_backup)
                );
                assert_eq!(plan.mode.contains("будут удалены"), fresh);
                assert_eq!(plan.mode.contains("текущим данным колонки"), !fresh);
                assert_eq!(plan.mode.contains("Без проверки"), params.no_backup);
                assert_eq!(plan.mode.contains("ADB по USB"), params.adbd);
                Ok(())
            },
            &|event| {
                if !params.adbd {
                    assert!(!matches!(
                        event,
                        Progress::WaitingForAdb | Progress::AdbChecked(_)
                    ));
                }
            },
        )
        .unwrap();

        let mut expected = vec![];
        if !params.no_backup {
            expected.push(Backup);
        }
        expected.extend([CheckFirmware, Measure, Confirm]);
        if !fresh {
            expected.push(ReadData);
        }
        expected.extend([
            Build {
                base: (!fresh).then_some(42),
                adbd: params.adbd,
            },
            Write,
            Reboot,
        ]);
        if params.adbd {
            expected.push(CheckAdb);
        }
        assert_eq!(
            trace.take(),
            expected,
            "{params:?}, restricted={restricted_loader}"
        );
        assert!(!device.work_dir.borrow().as_ref().unwrap().exists());
    }
}

#[test]
fn repeat_flash_reads_the_latest_data_and_leaves_the_rollback_point_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let entry = catalog::publish_system(dir.path(), "44.90");
    let mut device = Device {
        capture: Some((dir.path().to_owned(), "44.90")),
        ..Default::default()
    };
    for byte in [2, 3] {
        device.live_byte = byte;
        jailbreak(
            &mut device,
            &Params::default(),
            &|_, backup| {
                assert_eq!(backup.unwrap().manifest, entry.manifest);
                Ok(None)
            },
            &|_| Ok(()),
            &|_| {},
        )
        .unwrap();
        assert!(device.trace.take().contains(&Build {
            base: Some(byte),
            adbd: true
        }));
        entry.verify().unwrap();
        assert_eq!(
            jb_core::backup_catalog::read(dir.path()).unwrap().manifest,
            entry.manifest
        );
    }
}

#[test]
fn restricted_loader_requires_both_explicit_choices_and_never_takes_or_restores_backups() {
    let mut device = Device {
        restricted_loader: true,
        restore: Some(capture()),
        ..Default::default()
    };
    jb_core::scenario::backup(&mut device, &|_| {}).unwrap_err();
    restore(&mut device, &|_| panic!("no restore"), &|_| {}).unwrap_err();
    for (no_backup, format_userdata) in [(false, false), (true, false), (false, true)] {
        let err = jailbreak(
            &mut device,
            &Params {
                no_backup,
                format_userdata,
                ..Default::default()
            },
            &|_, _| Ok(None),
            &|_| Ok(()),
            &|_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("--no-backup --format-userdata"));
        assert!(device.trace.take().is_empty());
    }
}

#[test]
fn missing_or_incomplete_live_data_never_falls_back_to_a_backup_or_formatting() {
    for no_backup in [false, true] {
        for read_size in [None, Some(0), Some(4095), Some(4097)] {
            let mut device = Device {
                fail_read: read_size.is_none(),
                read_size,
                ..Default::default()
            };
            jailbreak(
                &mut device,
                &Params {
                    no_backup,
                    ..Default::default()
                },
                &|_, _| Ok(None),
                &|_| Ok(()),
                &|_| {},
            )
            .unwrap_err();
            assert_eq!(
                device.trace.take(),
                if no_backup {
                    vec![Measure, ReadData]
                } else {
                    vec![Backup, Measure, ReadData]
                }
            );
        }
    }
}

#[test]
fn incomplete_image_stops_before_a_firmware_update_and_cleans_up_both_files() {
    use jb_core::firmware::{BootSlot, FirmwareInfo};
    let mut device = Device {
        short_build: true,
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let entry = catalog::publish_system(dir.path(), "32.7-prod");
    let info = FirmwareInfo::from_backup(&entry, BootSlot::A, |data| Ok(data.to_vec())).unwrap();
    let update = jb_core::ota::Update::new(Model::Capsula, info).unwrap();
    let error = jailbreak(
        &mut device,
        &Params::default(),
        &|_, _| Ok(Some(update.clone())),
        &|_| Ok(()),
        &|_| {},
    )
    .unwrap_err();
    assert!(error.to_string().contains("размер собранного образа"));
    assert!(!device.work_dir.borrow().as_ref().unwrap().exists());
    assert_eq!(
        device.trace.take(),
        [
            Backup,
            Measure,
            ReadData,
            Build {
                base: Some(0),
                adbd: true
            }
        ]
    );
}

#[test]
fn post_flash_diagnostics_are_optional_and_never_repeat_the_write() {
    let ip = std::net::Ipv4Addr::new(192, 0, 2, 42);
    for (wifi, adb, expected) in [
        (false, Some(Ok(ip)), AdbStatus::Connected(ip)),
        (true, Some(Ok(ip)), AdbStatus::Connected(ip)),
        (
            false,
            None,
            AdbStatus::NoIp {
                wifi_requested: false,
            },
        ),
        (
            true,
            None,
            AdbStatus::NoIp {
                wifi_requested: true,
            },
        ),
        (
            false,
            Some(Err("timeout")),
            AdbStatus::Unavailable("Не удалось проверить ADB по USB. timeout".into()),
        ),
    ] {
        let mut device = Device {
            adb: std::collections::VecDeque::from([adb.transpose()]).into(),
            ..Default::default()
        };
        let params = Params {
            wifi: wifi.then(|| jb_core::overlay::WifiNetwork::new("test", "password").unwrap()),
            ..Default::default()
        };
        let result = std::cell::RefCell::new(None);
        jailbreak(
            &mut device,
            &params,
            &|_, _| Ok(None),
            &|_| Ok(()),
            &|event| {
                if let Progress::AdbChecked(status) = event {
                    assert!(result.replace(Some(status)).is_none());
                }
            },
        )
        .unwrap();
        let status = result.into_inner().unwrap();
        assert_eq!(status, expected);
        assert_eq!(
            status.warning().is_some(),
            adb.is_some_and(|r| r.is_err()) || (wifi && adb.is_none())
        );
        assert_eq!(
            device.trace.take().iter().filter(|c| **c == Write).count(),
            1
        );
    }
}

fn capture() -> RestoreSet {
    let mut manifest = catalog::manifest(Model::Capsula);
    manifest.images = [
        ("uboot", 1024, true),
        ("boot_b", 512, true),
        ("data", 4096, true),
    ]
    .map(|(name, size, complete)| ImageEntry {
        partition: name.into(),
        file: format!("{name}.img"),
        size,
        complete,
        sha256: String::new(),
    })
    .into();
    RestoreSet {
        entry: BackupEntry {
            dir: "backup".into(),
            manifest,
        },
        note: "Включая разметку.",
        extra_bytes: 512,
    }
}

#[test]
fn restore_confirms_the_entire_backup_and_counts_metadata_without_a_new_capture() {
    let mut device = Device {
        restore: Some(capture()),
        ..Device::default()
    };
    let trace = device.trace.clone();
    restore(
        &mut device,
        &|plan| {
            trace.push(Confirm);
            assert!(
                plan.kind == jb_core::scenario::WriteKind::RestoreBackup
                    && plan.mode.contains("Включая разметку")
            );
            assert_eq!(plan.size, 6144);
            assert_eq!(plan.data, DataAction::Restore);
            assert_eq!(
                plan.backup.as_ref().unwrap().created_utc,
                catalog::manifest(Model::Capsula).created_utc
            );
            assert!(
                plan.mode
                    .contains(&catalog::manifest(Model::Capsula).created_utc)
            );
            assert!(plan.mode.contains("будут заменены"));
            Ok(())
        },
        &|_| {},
    )
    .unwrap();
    assert_eq!(
        trace.take(),
        [
            SelectImages,
            Confirm,
            Restore(vec!["uboot".into(), "boot_b".into(), "data".into()]),
            Reboot
        ]
    );
}

#[test]
fn restore_rejects_an_incomplete_inventory_before_confirmation() {
    let mut empty = capture();
    empty.entry.manifest.images.clear();
    let mut missing_data = capture();
    missing_data.entry.manifest.images.pop();
    let mut incomplete = capture();
    incomplete.entry.manifest.images[0].complete = false;
    let mut old = capture();
    old.entry.manifest.status = Status::LegacyPartial;
    for restore_set in [
        None,
        Some(empty),
        Some(missing_data),
        Some(incomplete),
        Some(old),
    ] {
        let mut device = Device {
            restore: restore_set,
            ..Device::default()
        };
        restore(&mut device, &|_| panic!("nothing to restore"), &|_| {}).unwrap_err();
        assert_eq!(device.trace.take(), [SelectImages]);
    }
}

#[test]
fn refusing_a_write_stops_before_build_or_restore() {
    let mut device = Device {
        restore: Some(capture()),
        ..Device::default()
    };
    let refuse = |_: &jb_core::scenario::WritePlan| bail!("cancel");
    jailbreak(
        &mut device,
        &Params::default(),
        &|_, _| Ok(None),
        &refuse,
        &|_| {},
    )
    .unwrap_err();
    assert_eq!(device.trace.take(), [Backup, Measure]);
    restore(&mut device, &refuse, &|_| {}).unwrap_err();
    assert_eq!(device.trace.take(), [SelectImages]);
}
