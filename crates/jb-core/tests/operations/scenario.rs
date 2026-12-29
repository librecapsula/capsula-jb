use super::{Call::*, Device, catalog};
use anyhow::bail;
use jb_core::backup_catalog::{BackupEntry, ImageEntry, Status};
use jb_core::model::Model;
use jb_core::progress::{AdbStatus, Progress};
use jb_core::scenario::{Params, RestoreSet, jailbreak, restore};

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
    for (params, has_base, fresh) in [
        (&patch, true, false),
        (&patch, false, true),
        (&format, true, true),
        (&skip, true, true),
        (&without_adb, true, false),
    ] {
        let mut device = Device {
            base: has_base.then(|| "original.img".into()),
            ..Device::default()
        };
        let trace = device.trace.clone();
        jailbreak(
            &mut device,
            params,
            &|_, _| {
                trace.push(CheckFirmware);
                Ok(None)
            },
            &|plan| {
                trace.push(Confirm);
                assert!(plan.update.is_none());
                assert_eq!(
                    (plan.size, plan.fresh, plan.no_backup),
                    (4096, fresh, params.no_backup)
                );
                assert_eq!(
                    plan.mode.lines().next(),
                    Some(if fresh { "fresh" } else { "patch" })
                );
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

        let mut expected = vec![
            if params.no_backup { SkipBackup } else { Backup },
            CheckFirmware,
            Measure,
            Confirm,
            Build {
                base: (!fresh).then(|| "original.img".into()),
                adbd: params.adbd,
            },
            Write,
            Reboot,
        ];
        if params.adbd {
            expected.push(CheckAdb);
        }
        assert_eq!(trace.take(), expected, "{params:?}, base={has_base}");
    }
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
            adb,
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
    manifest.status = Status::Partial;
    manifest.images = [
        ("uboot", 1024, true),
        ("boot_b", 512, false),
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
    RestoreSet::from_verified(BackupEntry {
        dir: "backup".into(),
        manifest,
    })
}

#[test]
fn restore_confirms_only_intact_images_without_taking_a_new_backup() {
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
                    && plan.mode.contains("boot_b")
            );
            assert_eq!(plan.size, 5120);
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
            Restore(vec!["uboot".into(), "data".into()]),
            Reboot
        ]
    );
}

#[test]
fn restore_without_intact_images_stops_before_confirmation() {
    for restore_set in [
        None,
        Some(RestoreSet {
            items: vec![],
            skipped: vec!["data".into()],
        }),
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
