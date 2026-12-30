//! Exercise the public workflow contracts without USB or a user interface.

mod catalog;
mod scenario;
mod session;

use anyhow::{Context, Result};
use jb_core::backend::{Backend, ConnectError};
use jb_core::backup_catalog;
use jb_core::firmware::{self, BootSlot, FirmwareInfo};
use jb_core::model::Model;
use jb_core::overlay::{JailbreakStatus, Overlay};
use jb_core::progress::ProgressFn;
use jb_core::scenario::{BackupState, Platform, Prepared, RecoverySource, RestoreItem, RestoreSet};
use jb_core::session::Identity;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, PartialEq)]
enum Call {
    Backup,
    SkipBackup,
    Report,
    CheckFirmware,
    ReadFirmware,
    ReadJailbreak,
    Measure,
    Confirm,
    Build { base: Option<PathBuf>, adbd: bool },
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

#[derive(Default)]
struct Device {
    trace: Trace,
    absent: bool,
    fail_update: bool,
    adb: Option<Result<std::net::Ipv4Addr, &'static str>>,
    marker: std::cell::RefCell<Vec<u8>>,
    recovery: bool,
    connection_errors: VecDeque<ConnectError>,
    // Optional on-disk capture and the devinfo to publish on first backup.
    capture: Option<(PathBuf, &'static str)>,
    live: Option<(BootSlot, &'static str)>,
    jailbreak: Option<JailbreakStatus>,
    base: Option<PathBuf>,
    restore: Option<RestoreSet>,
}

const SERIAL: &str = "TESTSERIAL";

impl Backend for Device {
    fn name(&self) -> &'static str {
        "test"
    }

    fn present(&self) -> Result<bool> {
        Ok(!self.absent)
    }

    fn connect(&mut self, _: Option<Duration>, _: ProgressFn) -> Result<Identity, ConnectError> {
        if let Some(error) = self.connection_errors.pop_front() {
            return Err(error);
        }
        Ok(Identity {
            model: if self.recovery {
                Model::CapsulaMiniAmlogic
            } else {
                Model::Capsula
            },
            serial: SERIAL.into(),
            firstgen: false,
            caveats: vec![],
        })
    }

    fn firmware_reader(&self) -> firmware::Reader {
        // The entire synthetic system image is the devinfo payload.
        |entry| FirmwareInfo::from_backup(entry, BootSlot::A, |data| Ok(data.to_vec()))
    }
}

impl Platform for Device {
    fn read_firmware(&mut self, _: ProgressFn) -> Result<Option<FirmwareInfo>> {
        self.trace.push(Call::ReadFirmware);
        if self.recovery {
            return Err(firmware::RecoveryAvailable { size: 5678 }.into());
        }
        let Some((slot, version)) = self.live else {
            return Ok(None);
        };
        let data = format!("\x7fELF\0Capsule-14\0PLATFORM=%s\n\0{version}\0FW_VERSION=%s\n\0");
        FirmwareInfo::from_device(slot, data.as_bytes(), |data| Ok(data.to_vec())).map(Some)
    }

    fn read_jailbreak(&mut self, _: ProgressFn) -> Result<JailbreakStatus> {
        self.trace.push(Call::ReadJailbreak);
        Ok(self.jailbreak.clone().unwrap_or(JailbreakStatus::NotFound))
    }

    fn ensure_backup(&mut self, no_backup: bool, _: ProgressFn) -> Result<Prepared> {
        self.trace.push(if no_backup {
            Call::SkipBackup
        } else {
            Call::Backup
        });
        let mut dumped = false;
        let mut dir = None;
        if !no_backup && let Some((path, version)) = &self.capture {
            if backup_catalog::read(path).is_none() {
                catalog::publish_system(path, version);
                dumped = true;
            }
            dir = Some(path.clone());
        }
        Ok(Prepared {
            base: if no_backup { None } else { self.base.clone() },
            dumped,
            dir,
            complete: !no_backup,
        })
    }

    fn backup_state(&self) -> BackupState {
        self.capture
            .as_ref()
            .and_then(|(path, _)| backup_catalog::read(path))
            .map_or(BackupState::None, BackupState::from)
    }

    fn data_size(&mut self, _: ProgressFn) -> Result<u64> {
        self.trace.push(Call::Measure);
        Ok(4096)
    }

    fn data_partition(&self) -> &'static str {
        "data"
    }

    fn describe_write(&self, fresh: bool, _: bool) -> String {
        if fresh { "fresh" } else { "patch" }.into()
    }

    fn describe_restore(&self) -> String {
        "restore".into()
    }

    fn build_data_image(
        &self,
        base: Option<&Path>,
        _: &Path,
        size: u64,
        overlay: &Overlay,
        _: ProgressFn,
    ) -> Result<()> {
        assert_eq!(size, 4096);
        *self.marker.borrow_mut() = overlay
            .files
            .iter()
            .find(|f| f.path.ends_with("/etc/jailbreak"))
            .unwrap()
            .data
            .clone();
        self.trace.push(Call::Build {
            base: base.map(Path::to_owned),
            adbd: overlay
                .files
                .iter()
                .any(|f| f.path.ends_with("/usr/bin/adbd")),
        });
        Ok(())
    }

    fn update_firmware(&mut self, update: &jb_core::ota::Update, _: ProgressFn) -> Result<()> {
        self.trace.push(Call::Update(update.slot()));
        anyhow::ensure!(!self.fail_update, "update failed");
        Ok(())
    }

    fn write_data_image(&mut self, _: &Path, _: ProgressFn) -> Result<()> {
        self.trace.push(Call::Write);
        Ok(())
    }

    fn restore_set(&mut self) -> Result<RestoreSet> {
        self.trace.push(Call::SelectImages);
        self.restore.take().context("missing capture")
    }

    fn write_restore(&mut self, items: &[RestoreItem], _: ProgressFn) -> Result<()> {
        self.trace.push(Call::Restore(
            items.iter().map(|item| item.partition.clone()).collect(),
        ));
        Ok(())
    }

    fn verify_recovery_backup(
        &self,
        entry: &backup_catalog::BackupEntry,
        _: &FirmwareInfo,
    ) -> Result<()> {
        self.trace.push(Call::CheckRecoveryBackup);
        Ok(entry.verify()?)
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
        self.adb.transpose().map_err(|why| anyhow::anyhow!(why))
    }

    fn report_backup(&self, _: &Prepared) {
        self.trace.push(Call::Report);
    }
}
