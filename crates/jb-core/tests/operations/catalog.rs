use super::SERIAL;
use jb_core::backup_catalog::{self, BackupEntry, BackupManifest, FORMAT, ImageEntry, Status};
use jb_core::backup_store::file_sha256;
use jb_core::firmware::{BootSlot, FirmwareInfo};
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

pub(super) fn publish_system(dir: &Path, version: &str) -> BackupEntry {
    let mut m = manifest(Model::Capsula);
    m.images.push(system_image(dir, BootSlot::A, version));
    m.images.push(system_image(dir, BootSlot::B, "28.7-prod"));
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
    backup_catalog::publish(&dir, manifest(Model::CapsulaMiniAmlogic)).unwrap();
    assert!(backup_catalog::open(root.path(), model, SERIAL).is_none());
    assert!(backup_catalog::delete(&dir, model, SERIAL).is_err());
    assert!(dir.join(backup_catalog::MANIFEST).exists());
    backup_catalog::publish(&dir, manifest(model)).unwrap();
    fs::rename(&dir, dir.with_file_name("OTHER")).unwrap();
    assert!(backup_catalog::open(root.path(), model, "OTHER").is_none());
}

#[test]
fn patch_base_requires_one_intact_image_in_a_complete_backup() {
    let dir = tempdir().unwrap();
    let mut entry = publish_system(dir.path(), "44.90");
    assert_eq!(
        entry.patch_base("system_a").unwrap(),
        dir.path().join("system_a.img")
    );
    entry.manifest.status = Status::Partial;
    assert!(entry.patch_base("system_a").is_err());
    entry.manifest.status = Status::Complete;
    entry.manifest.images[0].complete = false;
    assert!(entry.patch_base("system_a").is_err());
    entry.manifest.images[0].complete = true;
    entry.manifest.images.push(entry.manifest.images[0].clone());
    assert!(entry.patch_base("system_a").is_err());
}
