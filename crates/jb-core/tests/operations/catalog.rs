use super::SERIAL;
use jb_core::backup_catalog::{self, BackupEntry, BackupManifest, FORMAT, ImageEntry, Status};
use jb_core::backup_store::file_sha256;
use jb_core::firmware::{BootSlot, FirmwareInfo, Reader};
use jb_core::model::Model;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

pub(super) fn manifest(model: Model) -> BackupManifest {
    BackupManifest {
        format: FORMAT,
        model,
        serial: SERIAL.into(),
        created_utc: "2026-01-01T00:00:00Z".into(),
        tool_version: "test".into(),
        status: Status::Complete,
        notes: vec![],
        images: vec![],
        extras: vec![],
    }
}

fn system_image(dir: &Path, slot: BootSlot, version: &str) -> ImageEntry {
    let partition = slot.system_partition();
    let file = format!("{partition}.img");
    let path = dir.join(&file);
    let data = format!("\x7fELF\0Capsule-15\0PLATFORM=%s\n\0{version}\0FW_VERSION=%s\n\0");
    fs::write(&path, &data).unwrap();
    ImageEntry {
        partition: partition.into(),
        file,
        sha256: file_sha256(&path).unwrap(),
        size: data.len() as u64,
        complete: true,
    }
}

pub(super) fn data_image() -> ImageEntry {
    ImageEntry {
        partition: "data".into(),
        file: "data.img".into(),
        sha256: String::new(),
        size: 4096,
        complete: true,
    }
}

pub(super) fn publish_system(dir: &Path, version: &str) -> BackupEntry {
    let mut m = manifest(Model::Capsula);
    m.images.push(system_image(dir, BootSlot::A, version));
    m.images.push(system_image(dir, BootSlot::B, "28.7-prod"));
    let mut data = data_image();
    let path = dir.join(&data.file);
    fs::write(&path, [1; 4096]).unwrap();
    data.sha256 = file_sha256(&path).unwrap();
    m.images.push(data);
    for partition in ["boot_a", "vbmeta_a", "boot_b", "vbmeta_b"] {
        let file = format!("{partition}.img");
        let path = dir.join(&file);
        fs::write(&path, [1; 512]).unwrap();
        m.images.push(ImageEntry {
            partition: partition.into(),
            file,
            sha256: file_sha256(&path).unwrap(),
            size: 512,
            complete: true,
        });
    }
    backup_catalog::publish(dir, m).unwrap()
}

#[test]
fn backup_versions_and_boot_selection_are_independent() {
    let dir = tempdir().unwrap();
    let entry = publish_system(dir.path(), "invalid");
    let reader = Reader {
        active_slot: |_| Ok(BootSlot::A),
        read_devinfo: |data| Ok(data.to_vec()),
    };
    let slots = reader.inspect_slots(&entry);
    assert_eq!(slots.active_slot, Some(BootSlot::A));
    assert_eq!(slots.version(BootSlot::A), None);
    assert_eq!(slots.version(BootSlot::B), Some("28.7-prod"));
    assert!(slots.active().is_none());

    let entry = publish_system(dir.path(), "44.90");
    let slots = Reader {
        active_slot: |_| anyhow::bail!("ambiguous selection"),
        ..reader
    }
    .inspect_slots(&entry);
    assert_eq!(slots.active_slot, None);
    assert!(slots.active().is_none());
    assert_eq!(slots.version(BootSlot::A), Some("44.90"));
    assert_eq!(slots.version(BootSlot::B), Some("28.7-prod"));

    let slots = Reader {
        active_slot: |_| Ok(BootSlot::B),
        read_devinfo: |data| {
            if data.windows(5).any(|s| s == b"44.90") {
                panic!("decoder failed in system_a");
            }
            Ok(data.to_vec())
        },
    }
    .inspect_slots(&entry);
    assert_eq!(slots.version(BootSlot::A), None);
    assert_eq!(slots.active().unwrap().fw_version, "28.7-prod");
}

#[test]
fn firmware_never_falls_back_to_the_other_slot() {
    let dir = tempdir().unwrap();
    let entry = publish_system(dir.path(), "44.90");
    let read = |slot| FirmwareInfo::from_backup(&entry, slot, |data| Ok(data.to_vec()));
    assert_eq!(read(BootSlot::B).unwrap().fw_version, "28.7-prod");
    fs::remove_file(dir.path().join("system_b.img")).unwrap();
    assert!(read(BootSlot::B).is_err());
    assert_eq!(read(BootSlot::A).unwrap().fw_version, "44.90");
}

#[test]
fn verification_rejects_bad_size_missing_and_external_files_independently() {
    let root = tempdir().unwrap();
    let dir = root.path().join("capture");
    fs::create_dir(&dir).unwrap();
    publish_system(&dir, "44.90");
    let mut entry = backup_catalog::read(&dir).unwrap();
    entry.verify().unwrap();

    entry.manifest.images[0].size += 1;
    assert!(entry.verify().is_err());
    entry.manifest.images[0].size -= 1;

    // A copy with the right checksum outside this capture must not count.
    fs::rename(dir.join("system_a.img"), root.path().join("system_a.img")).unwrap();
    assert!(entry.verify().is_err());
    entry.manifest.images[0].file = "../system_a.img".into();
    assert!(entry.verify().is_err());
}

#[test]
fn legacy_dump_without_a_v2_manifest_is_invisible() {
    let root = tempdir().unwrap();
    let dir = root.path().join(Model::Capsula.name()).join(SERIAL);
    fs::create_dir_all(&dir).unwrap();
    let image = system_image(&dir, BootSlot::A, "44.90");
    fs::write(
        dir.join("SHA256SUMS.txt"),
        format!("{}  {}\n", image.sha256, image.file),
    )
    .unwrap();
    fs::write(dir.join("SUCCESS.txt"), "SUCCESS\n").unwrap();
    assert!(backup_catalog::open(root.path(), Model::Capsula, SERIAL).is_none());
    assert!(backup_catalog::scan(root.path()).is_empty());
}

#[test]
fn lookup_requires_both_model_and_serial_even_after_a_directory_move() {
    let manifest = |model| {
        let mut m = manifest(model);
        m.images.push(data_image());
        m
    };
    let root = tempdir().unwrap();
    for &model in Model::ALL {
        let dir = root.path().join(model.name()).join(SERIAL);
        fs::create_dir_all(&dir).unwrap();
        backup_catalog::publish(&dir, manifest(model)).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join(backup_catalog::MANIFEST)).unwrap()).unwrap();
        assert_eq!(json["serial"], SERIAL);
        assert!(json.get("key").is_none());
        let entry = backup_catalog::open(root.path(), model, SERIAL).unwrap();
        assert_eq!(entry.manifest.model, model);
    }
    assert_eq!(backup_catalog::scan(root.path()).len(), Model::ALL.len());

    let model = Model::Capsula;
    let dir = root.path().join(model.name()).join(SERIAL);
    let confirmed = backup_catalog::open(root.path(), model, SERIAL).unwrap();
    backup_catalog::publish(&dir, manifest(Model::CapsulaMiniAmlogic)).unwrap();
    assert!(backup_catalog::open(root.path(), model, SERIAL).is_none());
    assert!(backup_catalog::delete(&confirmed, model, SERIAL).is_err());
    assert!(dir.join(backup_catalog::MANIFEST).exists());
    backup_catalog::publish(&dir, manifest(model)).unwrap();
    fs::rename(&dir, dir.with_file_name("OTHER")).unwrap();
    assert!(backup_catalog::open(root.path(), model, "OTHER").is_none());
}

#[test]
fn deletion_requires_the_confirmed_inventory_even_for_the_same_speaker_and_date() {
    let root = tempdir().unwrap();
    let dir = root.path().join(SERIAL);
    fs::create_dir(&dir).unwrap();
    let confirmed = publish_system(&dir, "41.40");
    let replacement = publish_system(&dir, "44.90");
    assert_eq!(confirmed.total_bytes(), replacement.total_bytes());
    assert!(backup_catalog::delete(&confirmed, Model::Capsula, SERIAL).is_err());
    replacement.verify().unwrap();

    backup_catalog::delete(&replacement, Model::Capsula, SERIAL).unwrap();
    assert!(!dir.exists());
}

#[test]
fn rollback_requires_one_intact_image_in_a_complete_backup() {
    let dir = tempdir().unwrap();
    let mut entry = publish_system(dir.path(), "44.90");
    entry.require_rollback_image("system_a").unwrap();
    entry.manifest.status = Status::LegacyPartial;
    assert!(entry.require_rollback_image("system_a").is_err());
    entry.manifest.status = Status::Complete;
    entry.manifest.images[0].complete = false;
    assert!(entry.require_rollback_image("system_a").is_err());
    entry.manifest.images[0].complete = true;
    entry.manifest.images.push(entry.manifest.images[0].clone());
    assert!(entry.require_rollback_image("system_a").is_err());
}

#[test]
fn both_models_restart_interrupted_captures_and_protect_published_backups() {
    use jb_core::backup::Format;
    use jb_core::scenario::BackupState;

    for &model in Model::ALL {
        let root = tempdir().unwrap();
        let parent = root.path();
        let dir = parent.join(SERIAL);
        let format = Format {
            model,
            check_incomplete: |path, _| {
                anyhow::ensure!(path.join("unfinished").is_file(), "unrecognized directory");
                Ok(())
            },
            inspect: |_, _| Ok(()),
            verify: |entry| Ok(entry.verify()?),
        };
        let attempt = |path: &Path| {
            assert!(!path.exists());
            fs::create_dir(path)?;
            fs::write(path.join("data.img"), [2; 4096])?;
            let mut m = manifest(model);
            let mut image = data_image();
            image.sha256 = file_sha256(&path.join("data.img"))?;
            m.images.push(image);
            Ok(backup_catalog::publish(path, m)?)
        };

        // A failure even after the first image was fully written leaves
        // no data for the next operation to mistake for current content.
        assert!(
            format
                .ensure(parent, SERIAL, |work| {
                    fs::create_dir(work)?;
                    fs::write(work.join("data.img"), [1; 4096])?;
                    assert!(!dir.exists());
                    anyhow::bail!("disconnected")
                })
                .is_err()
        );
        assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
        let saved = format.ensure(parent, SERIAL, attempt).unwrap();
        assert_eq!(fs::read(dir.join("data.img")).unwrap(), [2; 4096]);
        assert_eq!(saved.dir, dir);
        let never = |_: &Path| panic!("must not replace a published backup");
        assert_eq!(
            format.ensure(parent, SERIAL, never).unwrap().manifest,
            saved.manifest
        );
        fs::write(dir.join("data.img"), [3; 4096]).unwrap();
        assert!(format.ensure(parent, SERIAL, never).is_err());
        assert_eq!(fs::read(dir.join("data.img")).unwrap(), [3; 4096]);
        for kind in ["partial", "short", "empty", "no images"] {
            let mut bad = saved.manifest.clone();
            match kind {
                "partial" => bad.status = Status::LegacyPartial,
                "short" => bad.images[0].complete = false,
                "empty" => bad.images[0].size = 0,
                _ => bad.images.clear(),
            }
            let json = serde_json::to_vec(&bad).unwrap();
            let path = dir.join(backup_catalog::MANIFEST);
            let before = fs::read(&path).unwrap();
            assert!(backup_catalog::publish(&dir, bad).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
            // Simulate a published v2 file written by an older version.
            fs::write(&path, &json).unwrap();
            assert!(matches!(
                format.state(parent, SERIAL),
                BackupState::Invalid { .. }
            ));
            assert!(format.verified_existing(parent, SERIAL).is_err());
            assert!(format.ensure(parent, SERIAL, never).is_err());
            assert_eq!(fs::read(path).unwrap(), json);
        }
        fs::write(dir.join(backup_catalog::MANIFEST), b"{").unwrap();
        assert!(format.ensure(parent, SERIAL, never).is_err());
        assert!(matches!(
            format.state(parent, SERIAL),
            BackupState::Invalid { .. }
        ));

        // A recognized legacy attempt is kept aside, never used for input.
        let root = tempdir().unwrap();
        let parent = root.path();
        let dir = parent.join(SERIAL);
        fs::create_dir(&dir).unwrap();
        assert!(format.ensure(parent, SERIAL, never).is_err());
        fs::write(dir.join("unfinished"), b"old").unwrap();
        assert!(matches!(
            format.state(parent, SERIAL),
            BackupState::Incomplete
        ));
        assert!(format.existing(parent, SERIAL).is_err());
        assert_eq!(format.ensure(parent, SERIAL, attempt).unwrap().dir, dir);
        assert!(!dir.join("unfinished").exists());
        assert!(
            fs::read_dir(parent)
                .unwrap()
                .any(|e| { e.unwrap().path().join(SERIAL).join("unfinished").is_file() })
        );
    }
}
