//! Exercise the public workflow contracts without USB or a user interface.

mod catalog;
mod scenario;
mod session;

use anyhow::{Context, Result};
use jb_core::backend::{Backend, ConnectError};
use jb_core::backup_catalog;
use jb_core::firmware::{self, BootSlot, FirmwareInfo};
use jb_core::model::Model;
use jb_core::ota::BootPriorities;
use jb_core::overlay::{JailbreakStatus, Overlay};
use jb_core::progress::{Progress, ProgressFn};
use jb_core::scenario::{BackupState, Platform, RecoverySource, RestoreSet};
use jb_core::session::Identity;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, PartialEq)]
enum Call {
    Backup,
    CheckFirmware,
    ReadFirmware,
    InspectBoot,
    RepairBoot,
    ReadJailbreak,
    ReadData,
    Measure,
    Confirm,
    Build { base: Option<u8>, adbd: bool },
    Update(BootSlot),
    Write,
    SelectImages,
    WriteStock,
    CheckRecoveryBackup,
    RecoverBackup,
    Restore(Vec<String>),
    Reboot,
    CheckAdb,
}

/// The same recorder works with synchronous scenarios and the session worker.
#[derive(Clone, Default)]
struct Trace(Arc<Mutex<Vec<Call>>>);

impl Trace {
    fn push(&self, call: Call) {
        self.0.lock().unwrap().push(call);
    }

    fn take(&self) -> Vec<Call> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

type AdbReply = Result<Option<std::net::Ipv4Addr>, &'static str>;

#[derive(Default)]
struct Device {
    trace: Trace,
    model: Option<Model>,
    live_platform: Option<&'static str>,
    prepare_error: Option<anyhow::Error>,
    absent: bool,
    fail_update: bool,
    fail_write: bool,
    incompatible_target: bool,
    adb: std::cell::RefCell<VecDeque<AdbReply>>,
    marker: std::cell::RefCell<Vec<u8>>,
    recovery: bool,
    connection_errors: VecDeque<ConnectError>,
    // Optional on-disk capture and the devinfo to publish on first backup.
    capture: Option<(PathBuf, &'static str)>,
    live: Option<(BootSlot, &'static str)>,
    jailbreak: Option<JailbreakStatus>,
    restricted_loader: bool,
    firstgen: bool,
    boot_priorities: Option<BootPriorities>,
    fail_repair: bool,
    live_byte: u8,
    read_size: Option<usize>,
    fail_read: bool,
    short_build: bool,
    work_dir: std::cell::RefCell<Option<PathBuf>>,
    restore: Option<RestoreSet>,
}

const SERIAL: &str = "TESTSERIAL";

impl Backend for Device {
    fn name(&self) -> &'static str {
        "test"
    }

    fn prepare_connection(&mut self) -> Result<()> {
        match self.prepare_error.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn present(&self) -> Result<bool> {
        Ok(!self.absent)
    }

    fn connect(&mut self, _: Option<Duration>, _: ProgressFn) -> Result<Identity, ConnectError> {
        if let Some(error) = self.connection_errors.pop_front() {
            return Err(error);
        }
        Ok(Identity {
            model: self.model(),
            serial: SERIAL.into(),
            firstgen: self.firstgen,
            restricted_loader: self.restricted_loader,
        })
    }

    fn verify_backup(&self, entry: &backup_catalog::BackupEntry) -> Result<()> {
        Ok(entry.verify()?)
    }

    fn firmware_reader(&self) -> firmware::Reader {
        // The entire synthetic system image is the devinfo payload.
        firmware::Reader {
            active_slot: |_| Ok(BootSlot::A),
            read_devinfo: |data| Ok(data.to_vec()),
        }
    }
}

impl Platform for Device {
    fn model(&self) -> Model {
        self.model.unwrap_or(Model::Capsula)
    }

    fn read_firmware(&mut self, _: ProgressFn) -> Result<Option<FirmwareInfo>> {
        self.trace.push(Call::ReadFirmware);
        if self.recovery {
            return Err(firmware::RecoveryAvailable { size: 5678 }.into());
        }
        let Some((slot, version)) = self.live else {
            return Ok(None);
        };
        let platform = self.live_platform.unwrap_or("Capsule-14");
        let data = format!("\x7fELF\0{platform}\0PLATFORM=%s\n\0{version}\0FW_VERSION=%s\n\0");
        FirmwareInfo::from_device(slot, data.as_bytes(), |data| Ok(data.to_vec())).map(Some)
    }

    fn read_jailbreak(&mut self, _: ProgressFn) -> Result<JailbreakStatus> {
        self.trace.push(Call::ReadJailbreak);
        Ok(self.jailbreak.clone().unwrap_or(JailbreakStatus::NotFound))
    }

    fn backup_format(&self) -> Result<&'static jb_core::backup::Format> {
        unreachable!()
    }
    fn backup_serial(&self) -> Result<String> {
        Ok(SERIAL.to_owned())
    }
    fn capture_backup(&mut self, _: &Path, _: ProgressFn) -> Result<backup_catalog::BackupEntry> {
        unreachable!()
    }

    fn ensure_backup(&mut self, _: ProgressFn) -> Result<backup_catalog::BackupEntry> {
        self.trace.push(Call::Backup);
        if let Some((path, version)) = &self.capture {
            let entry = backup_catalog::read(path)
                .unwrap_or_else(|| catalog::publish_system(path, version));
            entry.verify().context(jb_core::backup::InvalidBackup)?;
            return Ok(entry);
        }
        let mut manifest = catalog::manifest(Model::Capsula);
        manifest.images.push(catalog::data_image());
        Ok(backup_catalog::BackupEntry {
            dir: PathBuf::new(),
            manifest,
        })
    }

    fn backup_state(&self) -> BackupState {
        assert!(
            !self.restricted_loader,
            "no backup scan in limited compatibility"
        );
        self.capture
            .as_ref()
            .and_then(|(path, _)| backup_catalog::read(path))
            .map_or(BackupState::None, |entry| BackupState::Complete {
                dir: entry.dir,
            })
    }

    fn data_size(&mut self, _: Option<&backup_catalog::BackupEntry>, _: ProgressFn) -> Result<u64> {
        self.trace.push(Call::Measure);
        Ok(4096)
    }

    fn data_partition(&self) -> &'static str {
        "data"
    }

    fn restricted_loader(&self) -> bool {
        self.restricted_loader
    }

    fn boot_priorities(&mut self, _: ProgressFn) -> Result<BootPriorities> {
        self.trace.push(Call::InspectBoot);
        self.boot_priorities.context("invalid A/B record")
    }

    fn repair_boot_priorities(&mut self, progress: ProgressFn) -> Result<()> {
        self.trace.push(Call::RepairBoot);
        progress(Progress::WriteStarted {
            name: "misc".into(),
        });
        anyhow::ensure!(!self.fail_repair, "misc readback failed");
        progress(Progress::Verified {
            name: "misc".into(),
        });
        Ok(())
    }

    fn read_data(&mut self, _: ProgressFn) -> Result<Vec<u8>> {
        self.trace.push(Call::ReadData);
        anyhow::ensure!(!self.fail_read, "read failed");
        Ok(vec![self.live_byte; self.read_size.unwrap_or(4096)])
    }

    fn build_data_image(
        &self,
        base: Option<&Path>,
        out: &Path,
        size: u64,
        overlay: &Overlay,
        _: ProgressFn,
    ) -> Result<Vec<u8>> {
        assert_eq!(size, 4096);
        *self.marker.borrow_mut() = overlay
            .files
            .iter()
            .find(|f| f.path.ends_with("/etc/jailbreak"))
            .unwrap()
            .data
            .clone();
        let dir = out.parent().unwrap();
        self.work_dir.replace(Some(dir.to_owned()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(dir.metadata()?.permissions().mode() & 0o077, 0);
        }
        let source = base.map(|path| {
            assert_eq!(path.parent(), Some(dir));
            let data = std::fs::read(path).unwrap();
            assert_eq!(data, vec![self.live_byte; 4096]);
            data[0]
        });
        std::fs::write(out, vec![0; if self.short_build { 2048 } else { 4096 }])?;
        self.trace.push(Call::Build {
            base: source,
            adbd: overlay
                .files
                .iter()
                .any(|f| f.path.ends_with("/usr/bin/adbd")),
        });
        Ok(std::fs::read(out)?)
    }

    fn update_firmware(
        &mut self,
        update: &jb_core::ota::Update,
        backup: Option<&backup_catalog::BackupEntry>,
        progress: ProgressFn,
    ) -> Result<()> {
        assert_eq!(update.model(), self.model());
        if let Some(dir) = self.work_dir.borrow().as_ref() {
            assert!(!dir.exists());
        }
        assert_eq!(backup.is_none(), self.restricted_loader);
        for &slot in update.target_slots() {
            let name = slot.system_partition().to_owned();
            progress(Progress::WriteStarted { name: name.clone() });
            self.trace.push(Call::Update(slot));
            anyhow::ensure!(!self.fail_update, "update failed");
            progress(if self.restricted_loader {
                Progress::Unverified { name }
            } else {
                Progress::Verified { name }
            });
        }
        Ok(())
    }

    fn write_data_image(&mut self, image: &[u8], progress: ProgressFn) -> Result<()> {
        assert_eq!(image, vec![0; 4096]);
        let name = self.data_partition().to_owned();
        progress(Progress::WriteStarted { name: name.clone() });
        self.trace.push(Call::Write);
        if self.fail_write {
            progress(Progress::TransferProgress {
                name,
                done: 1024,
                total: 4096,
            });
            anyhow::bail!(jb_core::backend::DeviceDisconnected);
        }
        progress(if self.restricted_loader {
            Progress::Unverified { name }
        } else {
            Progress::Verified { name }
        });
        Ok(())
    }

    fn restore_set(&mut self, _: ProgressFn) -> Result<RestoreSet> {
        self.trace.push(Call::SelectImages);
        self.restore.take().context("missing capture")
    }

    fn write_restore(&mut self, set: &RestoreSet, _: ProgressFn) -> Result<()> {
        self.trace.push(Call::Restore(
            set.entry
                .manifest
                .images
                .iter()
                .map(|item| item.partition.clone())
                .collect(),
        ));
        Ok(())
    }

    fn verify_recovery_backup(
        &self,
        entry: &backup_catalog::BackupEntry,
        _: &FirmwareInfo,
    ) -> Result<()> {
        self.trace.push(Call::CheckRecoveryBackup);
        anyhow::ensure!(!self.incompatible_target, "different layout");
        assert_eq!(entry.manifest.serial, SERIAL);
        Ok(())
    }

    fn write_recovery(&mut self, source: RecoverySource<'_>, _: ProgressFn) -> Result<()> {
        self.trace.push(match source {
            RecoverySource::Ota => Call::WriteStock,
            RecoverySource::Backup { .. } => Call::RecoverBackup,
        });
        Ok(())
    }

    fn finish(&mut self, _: ProgressFn) -> Result<()> {
        self.trace.push(Call::Reboot);
        Ok(())
    }

    fn check_adb(&self, stable: Duration, marker: &str) -> Result<Option<std::net::Ipv4Addr>> {
        assert_eq!(stable, Duration::from_secs(10));
        assert_eq!(marker.as_bytes(), self.marker.borrow().as_slice());
        self.trace.push(Call::CheckAdb);
        self.adb
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(None))
            .map_err(|why| anyhow::anyhow!(why))
    }
}
