//! The amlogic [`jb_core::backend::Backend`] and
//! [`jb_core::scenario::Platform`] implementation. The scenario
//! skeleton (jb-core) drives the hooks; this module owns everything
//! device-specific: the hot download-window catch, the checkpoint
//! capture across power cycles, the UBIFS image build and the chunked
//! write between windows.
//!
//! Platform notes measured on live hardware: the window is ~450 ms per
//! power-on (identify is accepted for ~450 ms), so the bus poll is at
//! the rockchip cadence; identify is sent immediately after open (it
//! also keeps the session alive); the first bulkcmd of a session is a
//! sacrificial `echo` (prime). The BootROM and the u-boot burning
//! gadget are indistinguishable on the bus (same VID:PID) — the stage
//! is told by identify, and only TPL (the u-boot gadget) carries the
//! storage commands. There is no signed WinUSB package for 1b8e:c003:
//! on Windows the board is moved to WinUSB once, manually (Zadig).

mod recovery;

use crate::capture::{self, BackupReport, OpenedCapture, Pass, Status};
use crate::env;
use crate::write::{WriteState, verify_pass, write_data_pass};
use amlogic::bbt::{BadBlockTable, ResolvedPartition};
use amlogic::{AmlogicSession, NusbTransport, Transport};
use anyhow::{Context, Result, anyhow, bail};
use jb_core::backend::{Backend, ConnectError, DeviceDisconnected};
use jb_core::backup_catalog::BackupEntry;
use jb_core::backup_store::read_verified;
use jb_core::config::Config;
use jb_core::firmware::{BootSlot, FirmwareInfo, MAX_SYSTEM_SIZE};
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::overlay::{JailbreakStatus, Overlay};
use jb_core::progress::{DeviceWait, Progress, ProgressFn};
use jb_core::scenario::{BackupState, Platform, Prepared, RecoverySource, RestoreItem, RestoreSet};
use jb_core::session::Identity;
use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The window-catch poll cadence: the u-boot window is ~450 ms, the bus
/// poll must confidently land inside (rockchip polls at 50 ms — the
/// same here).
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// The pause between open attempts in the hot loop (the flasher
/// reference spins at 10 ms).
const RETRY_PAUSE: Duration = Duration::from_millis(10);
/// How many consecutive failed open/identify attempts are tolerated
/// before a persistent problem (usually a driver on Windows) is
/// declared, instead of looping forever.
const MAX_OPEN_FAILURES: u32 = 10;
/// How long to wait for the column to leave the bus after a reset.
const REBOOT_WAIT: Duration = Duration::from_secs(30);
/// How many consecutive sessions without a byte of progress are
/// tolerated before a persistent problem (cable/driver/board) is
/// declared. A session with identify-keepalive moves tens of MiB
/// (measured 2026-10-31: 160 MiB), so zero progress is exactly a
/// cable/driver problem, not "too little time".
const MAX_STALLED_WINDOWS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutSource {
    /// The active boot image confirms the current partition layout.
    Device,
    /// The loader confirms only the target for recovery.
    Recovery,
}

/// Both maps are resolved against the live BBT and all store sizes.
#[derive(Clone, Debug)]
struct LiveLayout {
    bbt: BadBlockTable,
    partitions: Vec<ResolvedPartition>,
    source: LayoutSource,
}

enum PreflightError {
    Window(anyhow::Error),
    Fatal(anyhow::Error),
}

fn classify_amlogic_error(err: amlogic::Error, what: &str) -> PreflightError {
    let window = err.is_transport_loss();
    let err = anyhow::Error::new(err).context(what.to_string());
    if window {
        PreflightError::Window(err)
    } else {
        PreflightError::Fatal(err)
    }
}

fn classify_anyhow_error(err: anyhow::Error, what: &str) -> PreflightError {
    let window = err.chain().any(|cause| {
        cause
            .downcast_ref::<amlogic::Error>()
            .is_some_and(amlogic::Error::is_transport_loss)
    });
    let err = err.context(what.to_string());
    if window {
        PreflightError::Window(err)
    } else {
        PreflightError::Fatal(err)
    }
}

impl LiveLayout {
    fn partition(&self, name: &str) -> Option<&ResolvedPartition> {
        self.partitions.iter().find(|p| p.name == name)
    }

    fn require_current(self) -> Result<Self> {
        match self.source {
            LayoutSource::Device => Ok(self),
            LayoutSource::Recovery => Err(self.offer().into()),
        }
    }
}

fn is_allowed_partition(name: &str) -> bool {
    amlogic::PARTITIONS.iter().any(|(n, _, _)| *n == name)
        && !amlogic::nand::RESERVED.iter().any(|(n, _, _)| *n == name)
}

/// Keep a snapshot of the verified inputs across the confirmation dialog.
struct RestorePlan {
    bbt: BadBlockTable,
    images: Vec<RestoreItem>,
}

impl RestorePlan {
    fn prepare(
        entry: jb_core::backup_catalog::BackupEntry,
        serial: &str,
    ) -> Result<(Self, RestoreSet)> {
        let bbt = capture::verify_restore(&entry, serial)
            .context("проверка колонки, разметки, состава и SHA256 захвата")?;
        let mut set = RestoreSet::from_verified(entry);
        // Keep the boot stages intact until all other partitions passed read-back.
        set.items.sort_by_key(|i| match i.partition.as_str() {
            "bootloader" => 2,
            "tpl" => 1,
            _ => 0,
        });
        let plan = Self {
            bbt,
            images: set.items.clone(),
        };
        Ok((plan, set))
    }

    /// Pin all sources before the first erase. The total is bounded by the
    /// NAND (256 MiB). Retries and verification use these same bytes.
    fn load<'a>(
        &self,
        live: &'a LiveLayout,
        items: &[RestoreItem],
    ) -> Result<Vec<(&'a ResolvedPartition, Vec<u8>)>> {
        anyhow::ensure!(
            live.bbt == self.bbt,
            "BBT колонки отличается от захвата, восстановление остановлено"
        );
        anyhow::ensure!(
            !items.is_empty() && items == self.images,
            "изменился состав восстановления"
        );
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for item in items {
            let name = &item.partition;
            anyhow::ensure!(
                is_allowed_partition(name) && seen.insert(name),
                "запрещённый или повторный раздел {name}"
            );
            let rp = live.partition(name).context("нет раздела на устройстве")?;
            anyhow::ensure!(
                item.size == u64::from(rp.logical_size),
                "размер образа {name} не совпал с ёмкостью раздела"
            );
            result.push((rp, read_verified(&item.image, item.size, &item.sha256)?));
        }
        Ok(result)
    }
}

/// Bytes of capture on disk (for the treading-water detection):
/// partition images (.img), reserved areas (.bin), checkpoints
/// (.partial) and the environment.
fn captured_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    n.ends_with(".bin")
                        || n.ends_with(".img")
                        || n.ends_with(".partial")
                        || n == "env.txt"
                })
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .sum()
        })
        .unwrap_or(0)
}

/// Drive checkpoint capture passes between reconnects. The session slot
/// is emptied while a pass/reconnect runs; on stall it stays empty so an
/// unverified fresh session can never leak to a later command.
fn run_capture_loop<S, P, R>(
    session: &mut Option<S>,
    dir: &Path,
    mut pass: P,
    mut reconnect: R,
) -> Result<BackupReport>
where
    P: FnMut(&mut S, &Path) -> Result<Pass>,
    R: FnMut(S) -> Result<S>,
{
    let mut s = session.take().context(DeviceDisconnected)?;
    let mut last = captured_bytes(dir);
    let mut stalls = 0u32;
    loop {
        match pass(&mut s, dir)? {
            Pass::Done(report) => {
                *session = Some(s);
                return Ok(report);
            }
            Pass::Interrupted(reason) => {
                let now = captured_bytes(dir);
                stalls = if now > last { 0 } else { stalls + 1 };
                last = last.max(now);
                if stalls >= MAX_STALLED_WINDOWS {
                    // Do NOT put the session back: after a reconnect it
                    // may have failed before serial verification.
                    drop(s);
                    bail!(
                        "окна идут, а захват стоит на месте ({now} байт): {reason}\n  \
                         проверьте кабель/плату; окно ловится, но данные не идут"
                    );
                }
                log::info!("{reason}");
                s = reconnect(s)?;
            }
        }
    }
}

/// Read the u-boot environment over a fresh session (the identity
/// read). A session death at this step is a normal re-entry — this is
/// still only the first window — so up to three attempts with a
/// reconnect in between. Returns the (possibly re-entered) session and
/// the raw environment bytes.
fn capture_env(
    mut s: AmlogicSession<NusbTransport>,
    progress: &dyn Fn(jb_core::progress::Progress),
) -> Result<(AmlogicSession<NusbTransport>, Vec<u8>)> {
    let mut attempts = 0;
    loop {
        match env::capture_env_raw(&mut s) {
            Ok(raw) => return Ok((s, raw)),
            Err(e) => {
                attempts += 1;
                if attempts >= 3 {
                    return Err(e).context("чтение окружения U-Boot");
                }
                log::warn!("съём окружения не удался ({e:#}) — перезаход в окно");
                s = reconnect_window(s, progress)?;
            }
        }
    }
}

/// Re-enter the window: a warm cycle does not re-raise the gadget
/// (measured on a live board: `run try_auto_burn` + port reset produce
/// no re-enumeration) — ask for a power cycle and wait for the board on
/// the bus (flasher.sh `poll_for_device`).
fn reconnect_window(
    old: AmlogicSession<NusbTransport>,
    progress: &dyn Fn(jb_core::progress::Progress),
) -> Result<AmlogicSession<NusbTransport>> {
    drop(old);
    manual_reconnect(progress)
}

const POWER_CYCLE: &str = "Убедитесь, что колонка подключена к компьютеру по USB.\n\
    Отключите питание колонки и подключите его снова.\n\
    USB-кабель при этом оставьте подключённым.";

/// The manual re-entry: ask for a power cycle, wait for the board to
/// leave the bus (a dying gadget still hangs around and breaks the
/// bring-up open budget), then catch a fresh window.
fn manual_reconnect(
    progress: &dyn Fn(jb_core::progress::Progress),
) -> Result<AmlogicSession<NusbTransport>> {
    let wait = DeviceWait::begin(POWER_CYCLE, progress);
    let mut reminder = Instant::now();
    loop {
        wait.check()?;
        if !amlogic::present().unwrap_or(false) {
            break;
        }
        if reminder.elapsed() >= Duration::from_secs(30) {
            log::warn!("...плата всё ещё на шине: выдерните питание колонки и вставьте обратно");
            reminder = Instant::now();
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    bring_up_inner(None, progress, Some(wait))
}

/// The identity read from the u-boot environment keys the capture
/// directory; the environment is read from the device exactly once per
/// run (at connect, before the directory opens) and is recorded into
/// the capture, so a resume after a tool restart keeps the same
/// directory. A directory holding someone else's environment is
/// rejected (`capture::open_or_start`).
pub struct Amlogic {
    config: &'static Config,
    session: Option<AmlogicSession<NusbTransport>>,
    /// The environment bytes read at connect — the identity source and
    /// the input of `capture::open_or_start`.
    env_raw: Option<Vec<u8>>,
    /// The capture directory and its status after ensure_backup (the
    /// data-size gate and the backup-only report read it).
    capture: Option<(PathBuf, Status)>,
    /// Last live layout validated for this connected board; used to
    /// re-check the BBT after a preflight reconnect.
    last_live: Option<LiveLayout>,
    /// UBI parameters from the same active system as the live devinfo.
    rootfs: Option<crate::swupdate::Rootfs>,
    restore: Option<RestorePlan>,
    built_digest: Cell<Option<[u8; 32]>>,
    wait: Option<Duration>,
}

impl Amlogic {
    pub fn new() -> Self {
        Amlogic {
            config: Config::embedded(),
            session: None,
            env_raw: None,
            capture: None,
            last_live: None,
            rootfs: None,
            restore: None,
            built_digest: Cell::new(None),
            wait: None,
        }
    }
}

impl Default for Amlogic {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for Amlogic {
    fn firmware_reader(&self) -> jb_core::firmware::Reader {
        crate::firmware::read
    }

    fn verify_backup(&self, entry: &jb_core::backup_catalog::BackupEntry) -> Result<()> {
        capture::verify_catalog_entry(entry)
    }

    fn name(&self) -> &'static str {
        "amlogic"
    }

    fn present(&self) -> Result<bool> {
        match amlogic::present() {
            Ok(p) => Ok(p),
            // an instant enumeration failure (a node mid-rebind on
            // Windows) must not abort the wait
            Err(e) => {
                log::warn!("перечисление USB не удалось ({e}) — попробую снова");
                Ok(false)
            }
        }
    }

    fn wait_hint(&self) -> Option<&str> {
        Some(self.config.connect_text(Model::CapsulaMiniAmlogic))
    }

    fn connect(
        &mut self,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Identity, ConnectError> {
        self.wait = wait;
        self.capture = None;
        self.env_raw = None;
        self.last_live = None;
        self.rootfs = None;
        self.restore = None;
        self.built_digest.set(None);
        let s = bring_up(wait, progress)?;
        // identity: the environment before anything else; a session
        // death at this step is a normal re-entry, this is still only
        // the first window
        let (s, env_raw) = capture_env(s, progress)?;
        let serial = capture::serial_number(&env_raw).context("чтение окружения U-Boot")?;
        self.session = Some(s);
        self.env_raw = Some(env_raw);
        Ok(Identity {
            model: Model::CapsulaMiniAmlogic,
            serial,
            firstgen: false,
            caveats: vec![],
        })
    }
}

impl Platform for Amlogic {
    fn read_firmware(&mut self, progress: ProgressFn) -> Result<Option<FirmwareInfo>> {
        self.rootfs = None;
        let live = self.preflight_live_layout(progress)?;
        let env = self.env_raw.as_deref().context(DeviceDisconnected)?;
        let slot = crate::firmware::active_slot(capture::environment_text(env)?)?;
        let image = read_live_partition(
            &mut self.session,
            &live,
            slot.system_partition(),
            progress,
            |old| Self::reconnect_verified(old, env, &live, progress),
        )?;
        let info = match FirmwareInfo::from_device(slot, &image, crate::firmware::read_devinfo) {
            Ok(info) => info,
            Err(e) => {
                // A full, successful NAND read with an unrecognised payload.
                // USB/ECC errors above never become a recovery offer.
                env::require_mini(env)?;
                return Err(e.context(live.offer()));
            }
        };
        anyhow::ensure!(
            info.platform == recovery::PLATFORM,
            "неподдерживаемая платформа {}",
            info.platform
        );
        if info.check_version().is_err() {
            // An unsupported volume layout prevents an update, but does
            // not invalidate the firmware version we just read.
            self.rootfs = crate::swupdate::Rootfs::read(&image)
                .inspect_err(|e| log::warn!("обновление rootfs недоступно: {e:#}"))
                .ok();
        }
        Ok(Some(info))
    }

    fn read_jailbreak(&mut self, progress: ProgressFn) -> Result<JailbreakStatus> {
        let live = self.last_live.as_ref().context("разметка не проверена")?;
        anyhow::ensure!(live.source == LayoutSource::Device, "нет штатной разметки");
        let env = self.env_raw.as_deref().context(DeviceDisconnected)?;
        let image = read_live_partition(&mut self.session, live, "data", progress, |old| {
            Self::reconnect_verified(old, env, live, progress)
        })?;
        Ok(JailbreakStatus::inspect(|| {
            crate::data_image::read_marker(&image)
        }))
    }

    fn ensure_backup(&mut self, no_backup: bool, progress: ProgressFn) -> Result<Prepared> {
        let env_raw = self.env_raw.clone().context(DeviceDisconnected)?;
        self.capture = None;
        self.restore = None;
        self.built_digest.set(None);
        // The live validated layout/BBT is required on every flow,
        // including --no-backup and an already-finished backup: never
        // fall back to the hardcoded nominal map. Preflight retries
        // after a reconnect if the USB window expired while idle.
        let live = self.preflight_live_layout(progress)?;
        if no_backup {
            log::info!(
                "--no-backup: бэкап не снимаю — data будет собран с нуля, \
                 текущее содержимое теряется"
            );
            return Ok(Prepared {
                base: None,
                dumped: false,
                dir: None,
                complete: false,
            });
        }

        let opened =
            capture::open_or_start(&backup_root(), &env_raw).context("каталог захвата Amlogic")?;
        let (report, dumped) = match opened {
            OpenedCapture::Done(report) => {
                log::info!(
                    "бэкап уже есть в {} — дамп пропускаю (переместите каталог, \
                     чтобы снять заново)",
                    report.path.display()
                );
                (report, false)
            }
            OpenedCapture::Run(dir) => {
                let report = run_capture_loop(
                    &mut self.session,
                    &dir,
                    |s, dir| {
                        capture::capture_pass(s, dir, progress).context("проход захвата Amlogic")
                    },
                    |s| Self::reconnect_verified(s, &env_raw, &live, progress),
                )?;
                (report, true)
            }
        };
        self.capture = Some((report.path.clone(), report.status));
        Ok(Prepared {
            base: capture_base(&report),
            dumped,
            dir: Some(report.path),
            complete: report.status == Status::Complete,
        })
    }

    fn backup_state(&self) -> BackupState {
        let Some(env_raw) = &self.env_raw else {
            return BackupState::None;
        };
        let Ok(serial) = capture::serial_number(env_raw) else {
            return BackupState::None;
        };
        capture::peek_backup_state(&backup_root(), &serial)
    }

    fn data_size(&mut self, progress: ProgressFn) -> Result<u64> {
        let live = self.preflight_live_layout(progress)?;
        if let Some((path, status)) = &self.capture {
            anyhow::ensure!(
                *status == Status::Complete,
                "неполный захват нельзя использовать для записи, сохраните его отдельно и снимите новый бэкап"
            );
            let saved = BadBlockTable::parse_rsv(&std::fs::read(path.join("reserved-bbt.bin"))?)?;
            anyhow::ensure!(
                saved == live.bbt,
                "BBT изменилась с момента захвата, сохраните прежний бэкап отдельно и снимите новый"
            );
        }
        let data = live
            .partition("data")
            .ok_or_else(|| anyhow!("в живой разметке нет раздела data"))?;
        Ok(data.logical_size as u64)
    }

    fn data_partition(&self) -> &'static str {
        "data"
    }

    fn describe_write(&self, fresh: bool, no_backup: bool) -> String {
        if no_backup {
            "оверлей на чистый ubifs (--no-backup: бэкап не снимался, \
             текущее содержимое теряется)"
                .into()
        } else if fresh {
            "оверлей на чистый ubifs (--format-userdata, содержимое теряется)".into()
        } else {
            "оверлей поверх данных из бэкапа".into()
        }
    }

    fn describe_restore(&self) -> String {
        "Программа восстановит все целые разделы из бэкапа. Служебные области AML и окружение U-Boot сохранятся. \
         Изменения после создания бэкапа будут потеряны."
            .into()
    }

    fn build_data_image(
        &self,
        base: Option<&Path>,
        out: &Path,
        size: u64,
        overlay: &Overlay,
        progress: ProgressFn,
    ) -> Result<()> {
        self.built_digest.set(None);
        let digest = crate::data_image::build_verified(base, out, size, overlay, progress)
            .context("не удалось собрать образ раздела data с оверлеем")?;
        self.built_digest.set(Some(digest));
        Ok(())
    }

    fn update_firmware(
        &mut self,
        update: &jb_core::ota::Update,
        progress: ProgressFn,
    ) -> Result<()> {
        let env = self.env_raw.as_deref().context(DeviceDisconnected)?;
        let slot = update.slot();
        anyhow::ensure!(
            crate::firmware::active_slot(capture::environment_text(env)?)? == slot,
            "активный слот изменился после проверки прошивки, обновление остановлено"
        );
        let (dir, Status::Complete) = self.capture.as_ref().context("нет захвата")?
        else {
            bail!("для обновления нужен полный бэкап");
        };
        let entry = jb_core::backup_catalog::read(dir).context("не удалось открыть бэкап")?;
        entry.ensure_identity(Model::CapsulaMiniAmlogic, &capture::serial_number(env)?)?;
        let layout = self
            .last_live
            .as_ref()
            .context("нет проверенной разметки")?;
        let boot = layout
            .partition(slot.boot_partition())
            .context("нет boot")?;
        let system = layout
            .partition(slot.system_partition())
            .context("нет system")?;
        let previous = self
            .rootfs
            .as_ref()
            .context("нет параметров активного rootfs")?;
        // The backup must still cover this slot, but its UBI parameters
        // can predate an update or a slot change.
        let saved_size = entry
            .read_image(&system.name, system.logical_size.into())?
            .len();
        anyhow::ensure!(
            previous.size == system.logical_size as usize && saved_size == previous.size,
            "изменился размер system"
        );
        let data = update.download(progress)?;
        let images = crate::swupdate::prepare(&data, update, previous, boot.logical_size as usize)?;
        drop(data);

        // Download and UBIFS validation can outlive a USB window. Preflight
        // again, including identity, BBT and layout before the first erase.
        let live = self.preflight_live_layout(progress)?;
        let boot = live.partition(slot.boot_partition()).context("нет boot")?;
        let system = live
            .partition(slot.system_partition())
            .context("нет system")?;
        let s = self.session.take().context(DeviceDisconnected)?;
        let s = self.write_partition_one(s, &live, system, &images.system, progress)?;
        let s = self.write_partition_one(s, &live, boot, &images.boot, progress)?;
        self.session = Some(s);
        Ok(())
    }

    fn write_data_image(&mut self, image: &Path, progress: ProgressFn) -> Result<()> {
        self.write_partition_windowed("data", image, progress)
    }

    fn restore_set(&mut self) -> Result<RestoreSet> {
        self.restore = None;
        let env_raw = self.env_raw.clone().context(DeviceDisconnected)?;
        let serial = capture::serial_number(&env_raw)?;
        let entry =
            jb_core::backup_catalog::open(Path::new("backup"), Model::CapsulaMiniAmlogic, &serial)
                .ok_or_else(|| {
                    anyhow!(
                        "восстановление невозможно: нет верифицированного захвата {} \
                     для этой колонки; сначала снимите его — capsula-jb backup",
                        serial
                    )
                })?;
        let (plan, set) = RestorePlan::prepare(entry, &serial)?;
        self.restore = Some(plan);
        Ok(set)
    }

    fn write_restore(&mut self, items: &[RestoreItem], progress: ProgressFn) -> Result<()> {
        let plan = self
            .restore
            .take()
            .context("нет проверенного плана восстановления")?;
        let live = self.preflight_live_layout(progress)?;
        let images = plan.load(&live, items)?;
        let mut s = self.session.take().context(DeviceDisconnected)?;
        for (rp, image) in images {
            s = self.write_partition_one(s, &live, rp, &image, progress)?;
        }
        self.session = Some(s);
        Ok(())
    }

    fn verify_recovery_backup(&self, entry: &BackupEntry, info: &FirmwareInfo) -> Result<()> {
        anyhow::ensure!(
            info.platform == recovery::PLATFORM,
            "в бэкапе другая платформа"
        );
        let raw = self.env_raw.as_deref().context(DeviceDisconnected)?;
        self.last_live
            .as_ref()
            .context("нет проверенной разметки Mini")?
            .verify_backup(entry, raw)
    }

    fn write_recovery(&mut self, source: RecoverySource<'_>, progress: ProgressFn) -> Result<()> {
        self.recover_layout(source, progress)
    }

    fn finish(&mut self, _progress: ProgressFn) -> Result<()> {
        let mut s = self.session.take().context(DeviceDisconnected)?;
        // reboot (u-boot reset; the gadget dies mid-status — expected)
        // and wait for the board to leave the bus
        log::info!("перезагружаю колонку...");
        let _ = s.bulk_cmd("reset");
        drop(s);
        let start = Instant::now();
        while amlogic::present().unwrap_or(false) {
            if start.elapsed() >= REBOOT_WAIT {
                log::warn!(
                    "колонка не ушла с шины за {} с — проверьте её состояние",
                    REBOOT_WAIT.as_secs()
                );
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        Ok(())
    }

    fn check_adb(&self, stable: Duration, marker: &str) -> Result<Option<std::net::Ipv4Addr>> {
        let serial =
            capture::serial_number(self.env_raw.as_deref().context("нет окружения колонки")?)?;
        jb_adb::check(
            amlogic::monitor::ADB_USB_ID,
            jb_adb::Target::Serial(&serial),
            stable,
            self.wait,
            marker,
        )
    }

    fn report_backup(&self, prepared: &Prepared) {
        if !prepared.dumped {
            log::info!("nothing to do");
            return;
        }
        let Some((path, status)) = &self.capture else {
            return;
        };
        match status {
            Status::Complete => log::info!(
                "готово: полный захват {} (на колонку не писалось)",
                path.display()
            ),
            Status::Warnings => log::info!(
                "готово: захват {} — с укороченными разделами (бед-блоки; \
                 см. manifest.json и файлы .partial; на колонку не писалось)",
                path.display()
            ),
            other => log::warn!("неожиданный статус захвата: {other:?}"),
        }
    }
}

/// Completed NAND runs survive a dropped window. Reconnect verifies the
/// speaker, slot and BBT before resuming at the next logical byte.
fn read_live_partition<T: Transport>(
    session: &mut Option<AmlogicSession<T>>,
    live: &LiveLayout,
    partition: &str,
    progress: ProgressFn,
    mut reconnect: impl FnMut(AmlogicSession<T>) -> Result<AmlogicSession<T>>,
) -> Result<Vec<u8>> {
    let part = live
        .partition(partition)
        .with_context(|| format!("в живой разметке нет {partition}"))?;
    let total = u64::from(part.logical_size);
    let limit = if partition == "data" {
        u64::from(amlogic::nand::NAND_SIZE)
    } else {
        MAX_SYSTEM_SIZE
    };
    anyhow::ensure!(
        (1..=limit).contains(&total),
        "неверный размер {}",
        part.name
    );
    let mut s = session.take().context(DeviceDisconnected)?;
    let name = format!("чтение {}", part.name);
    progress(Progress::TransferStart {
        name: name.clone(),
        bytes: total,
    });
    let mut image = Vec::with_capacity(total as usize);
    let mut stalls = 0;
    loop {
        let start = image.len() as u32;
        let remaining = part.logical_size - start;
        match s.read_nand_good_runs(
            &live.bbt,
            part.off,
            part.physical_size,
            start,
            remaining,
            &mut image,
            &|done| {
                progress(Progress::TransferProgress {
                    name: name.clone(),
                    done: u64::from(start) + done as u64,
                    total,
                })
            },
        ) {
            Ok(n) => {
                anyhow::ensure!(
                    n == remaining as usize && image.len() as u64 == total,
                    "короткое чтение {}",
                    part.name
                );
                progress(Progress::TransferDone { name });
                *session = Some(s);
                return Ok(image);
            }
            Err(e) if e.is_transport_loss() => {
                stalls = if image.len() == start as usize {
                    stalls + 1
                } else {
                    0
                };
                anyhow::ensure!(
                    stalls < MAX_STALLED_WINDOWS,
                    "не удалось прочитать {}: {e}",
                    part.name
                );
                s = reconnect(s)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Operations needed for a live-layout preflight, abstracted so the
/// reconnect/verification loop can be regression-tested without USB.
trait PreflightSession {
    fn preflight_bbt(&mut self) -> amlogic::Result<Vec<u8>>;
    fn preflight_dtb(&mut self, slot: &str) -> amlogic::Result<Vec<u8>>;
    fn preflight_boot_magic(
        &mut self,
        bbt: &BadBlockTable,
        part: &ResolvedPartition,
    ) -> amlogic::Result<bool>;
    fn preflight_size(&mut self, name: &str, max_physical: u32) -> amlogic::Result<usize>;
    fn preflight_env(&mut self) -> anyhow::Result<Vec<u8>>;
}

impl<T: Transport> PreflightSession for AmlogicSession<T> {
    fn preflight_bbt(&mut self) -> amlogic::Result<Vec<u8>> {
        self.read_bbt_reserved()
    }

    fn preflight_dtb(&mut self, slot: &str) -> amlogic::Result<Vec<u8>> {
        self.read_dtb(slot)
    }

    fn preflight_boot_magic(
        &mut self,
        bbt: &BadBlockTable,
        part: &ResolvedPartition,
    ) -> amlogic::Result<bool> {
        let mut header = Vec::new();
        let size = amlogic::nand::PAGE_SIZE;
        self.read_nand_good_runs(
            bbt,
            part.off,
            part.physical_size,
            0,
            size,
            &mut header,
            &|_| {},
        )?;
        if header.len() != size as usize {
            return Err(amlogic::Error::InvalidResponse(
                "неполный заголовок boot".into(),
            ));
        }
        Ok(header.starts_with(b"ANDROID!"))
    }

    fn preflight_size(&mut self, name: &str, max_physical: u32) -> amlogic::Result<usize> {
        self.partition_readable_size_bounded(name, max_physical)
    }

    fn preflight_env(&mut self) -> anyhow::Result<Vec<u8>> {
        env::capture_env_raw(self)
    }
}

/// Resolve the current layout or a recovery target. Transport failures
/// and conflicting device or NAND information cannot authorize recovery.
fn live_layout_once_with<S: PreflightSession>(
    env_raw: &[u8],
    s: &mut S,
) -> std::result::Result<LiveLayout, PreflightError> {
    let bbt_raw = s
        .preflight_bbt()
        .map_err(|e| classify_amlogic_error(e, "чтение BBT с устройства"))?;
    let bbt = BadBlockTable::parse_rsv(&bbt_raw).map_err(|e| {
        PreflightError::Fatal(anyhow::Error::new(e).context("разбор BBT с устройства"))
    })?;
    let env_text = capture::environment_text(env_raw)
        .map_err(|e| PreflightError::Fatal(e.context("окружение u-boot")))?;
    let mut blob = None;
    let mut missing = Vec::new();
    // Only the stock boot path gives meaning to the boot and system slots.
    // With an unknown or missing command even an old, readable DTB could
    // describe a layout that is no longer in use.
    if env::value(env_text, "bootcmd") == Some(env::STOCK_BOOT) {
        for slot in capture::dtb_slots(Some(env_text)) {
            match s.preflight_dtb(slot) {
                Ok(b) => {
                    log::info!("amlogic: таблица разделов из DTB {slot}");
                    blob = Some(b);
                    break;
                }
                Err(amlogic::Error::MissingDtb(_)) => missing.push(slot),
                Err(e) => return Err(classify_amlogic_error(e, &format!("чтение DTB {slot}"))),
            }
        }
    }
    // A DTB from the other slot can rule out a foreign layout, but cannot
    // establish what the active slot currently boots.
    let source = if blob.is_some() && missing.is_empty() {
        LayoutSource::Device
    } else {
        env::require_mini(env_raw).map_err(PreflightError::Fatal)?;
        LayoutSource::Recovery
    };
    let size = |name: &str, bound| Ok(s.preflight_size(name, bound)?);
    let partitions = match blob {
        // A readable but foreign DTB is never grounds to use the fallback.
        Some(blob) => capture::checked_layout(&blob, &bbt, size),
        None => capture::checked_stock_layout(&bbt, size),
    }
    .map_err(|e| classify_anyhow_error(e, "проверка разметки NAND"))?;
    // A failed imgread alone might be an ECC error, or a busy loader.
    // Require a successful, independent NAND read showing a non-stock header.
    for slot in missing {
        let part = partitions
            .iter()
            .find(|p| p.name == slot)
            .expect("checked Mini layout");
        if s.preflight_boot_magic(&bbt, part)
            .map_err(|e| classify_amlogic_error(e, "проверка заголовка boot"))?
        {
            return Err(PreflightError::Fatal(anyhow!(
                "{slot} содержит заголовок Android, но U-Boot не прочитал DTB. Проверьте загрузчик и состояние NAND."
            )));
        }
    }
    Ok(LiveLayout {
        bbt,
        partitions,
        source,
    })
}

/// Re-read the serial number from the environment and (when expected) the BBT after
/// a reconnect; used by preflight retry and windowed writes.
fn verify_reconnect_identity_bbt_with<S: PreflightSession>(
    expected_env_raw: &[u8],
    s: &mut S,
    expected_bbt: Option<&BadBlockTable>,
) -> std::result::Result<(), PreflightError> {
    let expected_serial = capture::serial_number(expected_env_raw).map_err(|e| {
        PreflightError::Fatal(e.context("серийный номер из сохранённого окружения"))
    })?;
    let fresh_env = s
        .preflight_env()
        .map_err(|e| classify_anyhow_error(e, "съём окружения после переподключения"))?;
    let fresh_serial = capture::serial_number(&fresh_env)
        .map_err(|e| PreflightError::Fatal(e.context("серийный номер после переподключения")))?;
    if fresh_serial != expected_serial {
        return Err(PreflightError::Fatal(anyhow!(
            "после переподключения на шине другая колонка ({fresh_serial} вместо {expected_serial}) — \
             продолжать нельзя"
        )));
    }
    if env::value(
        capture::environment_text(expected_env_raw).map_err(PreflightError::Fatal)?,
        "bootcmd",
    ) != env::value(
        capture::environment_text(&fresh_env).map_err(PreflightError::Fatal)?,
        "bootcmd",
    ) || (env::require_mini(expected_env_raw).is_ok() && env::require_mini(&fresh_env).is_err())
    {
        return Err(PreflightError::Fatal(anyhow!(
            "после переподключения изменилось окружение загрузчика"
        )));
    }
    // A cold re-entry can change the boot decision even on the same board.
    // Do not continue a write using a slot selected before the reconnect.
    let slot = |raw: &[u8]| capture::environment_text(raw).and_then(crate::firmware::active_slot);
    if let Ok(expected) = slot(expected_env_raw)
        && slot(&fresh_env).ok() != Some(expected)
    {
        return Err(PreflightError::Fatal(anyhow!(
            "после переподключения не удалось подтвердить активный слот {expected}"
        )));
    }
    if let Some(expected_bbt) = expected_bbt {
        let bbt_raw = s
            .preflight_bbt()
            .map_err(|e| classify_amlogic_error(e, "чтение BBT после переподключения"))?;
        let bbt = BadBlockTable::parse_rsv(&bbt_raw).map_err(|e| {
            PreflightError::Fatal(anyhow::Error::new(e).context("разбор BBT после переподключения"))
        })?;
        if &bbt != expected_bbt {
            return Err(PreflightError::Fatal(anyhow!(
                "BBT изменился после переподключения — смещения разделов больше не совпадают"
            )));
        }
    }
    Ok(())
}

/// Preflight with reconnect retry on transport/window loss only.
/// Layout/BBT/store-size mismatches stay fatal immediately. A fresh
/// session is exposed to layout reads only AFTER its serial (and a
/// known BBT) has been verified; a fatal verification error drops the
/// unverified session instead of leaving it in the slot for reuse.
fn preflight_live_layout_loop<S: PreflightSession, R>(
    session: &mut Option<S>,
    expected_env_raw: &[u8],
    last_live: &mut Option<LiveLayout>,
    reconnect: &mut R,
) -> Result<LiveLayout>
where
    R: FnMut() -> Result<S>,
{
    // A previous failed capture may already have dropped the USB session.
    // Use the same verified re-entry as for an expired window, regardless
    // of whether a checkpoint or a previous layout exists.
    let mut current = session.take();
    let mut retries = 0;
    loop {
        let mut s = if let Some(s) = current.take() {
            s
        } else {
            retries += 1;
            anyhow::ensure!(
                retries <= MAX_STALLED_WINDOWS,
                "не удалось проверить разметку после переподключений"
            );
            let mut fresh = reconnect()?;
            let expected_bbt = last_live.as_ref().map(|layout| &layout.bbt);
            match verify_reconnect_identity_bbt_with(expected_env_raw, &mut fresh, expected_bbt) {
                Ok(()) => fresh,
                Err(PreflightError::Fatal(e)) => return Err(e),
                Err(PreflightError::Window(e)) => {
                    log::warn!("связь прервалась при проверке колонки: {e:#}");
                    continue;
                }
            }
        };
        match live_layout_once_with(expected_env_raw, &mut s) {
            Ok(live) => {
                if let Some(previous) = last_live.as_ref()
                    && (live.bbt != previous.bbt || live.partitions != previous.partitions)
                {
                    *session = Some(s);
                    bail!("BBT изменился между проверками — смещения разделов больше не совпадают");
                }
                *last_live = Some(live.clone());
                *session = Some(s);
                return Ok(live);
            }
            Err(PreflightError::Fatal(e)) => {
                *session = Some(s);
                return Err(e);
            }
            Err(PreflightError::Window(e)) => {
                log::warn!("связь прервалась при проверке разметки: {e:#}");
            }
        }
    }
}

impl Amlogic {
    /// Preflight the live layout, retrying after reconnect on
    /// transport/window loss only.
    fn preflight_live_layout(&mut self, progress: ProgressFn) -> Result<LiveLayout> {
        self.probe_layout(progress)?.require_current()
    }

    fn probe_layout(&mut self, progress: ProgressFn) -> Result<LiveLayout> {
        let env_raw = self.env_raw.clone().context(DeviceDisconnected)?;
        preflight_live_layout_loop(
            &mut self.session,
            &env_raw,
            &mut self.last_live,
            &mut || manual_reconnect(progress),
        )
    }

    /// A capture may leave this session open for the firmware check.
    /// Always confirm the boot selection against the connected device,
    /// even if the capture being resumed was made on another slot.
    fn reconnect_verified(
        old: AmlogicSession<NusbTransport>,
        env_raw: &[u8],
        live: &LiveLayout,
        progress: ProgressFn,
    ) -> Result<AmlogicSession<NusbTransport>> {
        let mut fresh = reconnect_window(old, progress)?;
        match verify_reconnect_identity_bbt_with(env_raw, &mut fresh, Some(&live.bbt)) {
            Ok(()) => Ok(fresh),
            Err(PreflightError::Window(e)) | Err(PreflightError::Fatal(e)) => {
                Err(e.context("проверка после переподключения"))
            }
        }
    }

    /// One partition write over the live resolved physical range,
    /// reconnecting between windows and re-verifying identity/BBT
    /// after every reconnect. Returns the (possibly new) session.
    fn write_partition_one(
        &mut self,
        s: AmlogicSession<NusbTransport>,
        live: &LiveLayout,
        rp: &ResolvedPartition,
        image: &[u8],
        progress: ProgressFn,
    ) -> Result<AmlogicSession<NusbTransport>> {
        let env = self.env_raw.as_deref().context(DeviceDisconnected)?;
        Self::program(s, live, rp, image, progress, |old| {
            Self::reconnect_verified(old, env, live, progress)
        })
    }

    fn program<T: Transport>(
        mut s: AmlogicSession<T>,
        live: &LiveLayout,
        rp: &ResolvedPartition,
        image: &[u8],
        progress: ProgressFn,
        mut reconnect: impl FnMut(AmlogicSession<T>) -> Result<AmlogicSession<T>>,
    ) -> Result<AmlogicSession<T>> {
        let partition = rp.name.as_str();
        let image_len = image.len();
        anyhow::ensure!(
            image_len == rp.logical_size as usize,
            "{partition}: размер образа не совпал с ёмкостью раздела"
        );
        // Compare with the same BL2 layout used for capture. Raw header
        // reads can establish equality, but must never authorize an erase:
        // on a mismatch the ordinary ECC read below still has to succeed.
        if partition == "bootloader" {
            let mut existing = Vec::with_capacity(image_len);
            s.read_bootloader(&live.bbt, 0, rp.logical_size, &mut existing, &|_| {})
                .context("проверка копий BL2 перед восстановлением")?;
            if existing == image {
                log::info!("bootloader уже совпадает с бэкапом, пропускаю стирание");
                return Ok(s);
            }
        }
        if matches!(partition, "tpl" | "bootloader") {
            let mut existing = Vec::with_capacity(image_len);
            s.read_nand_good_runs(
                &live.bbt,
                rp.off,
                rp.physical_size,
                0,
                rp.logical_size,
                &mut existing,
                &|_| {},
            )
            .with_context(|| format!("проверка {partition} перед стиранием"))?;
            if existing == image {
                log::info!("{partition} уже совпадает с бэкапом, пропускаю стирание");
                return Ok(s);
            }
        }
        let mut file = std::io::Cursor::new(image);
        log::info!(
            "запись {partition}: {} — физически {:#x}+{:#x}",
            humansize(image_len as u64),
            rp.off,
            rp.physical_size
        );
        progress(jb_core::progress::Progress::TransferStart {
            name: partition.into(),
            bytes: image_len as u64,
        });
        let mut st = WriteState::fresh();
        let mut last = 0usize;
        let mut stalls = 0u32;
        loop {
            let done = write_data_pass(
                &mut s,
                &mut file,
                rp.off,
                rp.physical_size,
                image_len,
                &mut st,
                &live.bbt,
                &|done| {
                    progress(jb_core::progress::Progress::TransferProgress {
                        name: partition.into(),
                        done: done as u64,
                        total: image_len as u64,
                    });
                },
            )
            .with_context(|| format!("проход записи {partition}"))?;
            if done {
                break;
            }
            stalls = if st.written > last { 0 } else { stalls + 1 };
            last = last.max(st.written);
            if stalls >= MAX_STALLED_WINDOWS {
                bail!(
                    "окна идут, а запись {partition} стоит на месте ({}/{}): \
                     проверьте кабель/плату",
                    humansize(st.written as u64),
                    humansize(image_len as u64)
                );
            }
            log::info!(
                "записано {} из {} ({partition}) — нужно свежее окно",
                humansize(st.written as u64),
                humansize(image_len as u64)
            );
            s = reconnect(s).context("перезаход в окно записи")?;
        }
        progress(jb_core::progress::Progress::TransferDone {
            name: partition.into(),
        });
        let name = format!("проверка {partition}");
        progress(jb_core::progress::Progress::TransferStart {
            name: name.clone(),
            bytes: image_len as u64,
        });
        let mut verified = 0;
        let mut stalls = 0;
        loop {
            let before = verified;
            if verify_pass(&mut s, rp, &live.bbt, image, &mut verified, &|done| {
                progress(jb_core::progress::Progress::TransferProgress {
                    name: name.clone(),
                    done: done as u64,
                    total: image_len as u64,
                });
            })
            .with_context(|| format!("контрольное чтение {partition}"))?
            {
                break;
            }
            stalls = if verified == before { stalls + 1 } else { 0 };
            anyhow::ensure!(
                stalls < MAX_STALLED_WINDOWS,
                "не удалось проверить запись {partition}"
            );
            s = reconnect(s).context("переподключение при контрольном чтении")?;
        }
        progress(jb_core::progress::Progress::TransferDone { name });
        Ok(s)
    }

    /// The chunked partition write between power-cycle windows (the
    /// jailbreak's data write): validate the live layout, resolve the
    /// partition physically and write through its BBT good runs.
    fn write_partition_windowed(
        &mut self,
        partition: &str,
        image: &Path,
        progress: ProgressFn,
    ) -> Result<()> {
        if !is_allowed_partition(partition) {
            bail!("раздел {partition:?} нельзя прошивать (reserved или неизвестный)");
        }
        let live = self.preflight_live_layout(progress)?;
        let rp = live
            .partition(partition)
            .ok_or_else(|| anyhow!("в живой разметке нет раздела {partition}"))?
            .clone();
        let digest = self
            .built_digest
            .take()
            .context("нет проверенного образа data")?;
        let image = read_verified(image, rp.logical_size.into(), &hex::encode(digest))?;
        let s = self.session.take().context(DeviceDisconnected)?;
        let s = self.write_partition_one(s, &live, &rp, &image, progress)?;
        self.session = Some(s);
        Ok(())
    }
}

/// The capture's data partition as the patch base: published as the
/// numbered image (08_data.img). Only complete backups pass data_size.
fn capture_base(report: &BackupReport) -> Option<PathBuf> {
    let data = report.path.join(capture::image_file("data"));
    match report.status {
        Status::Complete => Some(data),
        Status::Warnings if data.is_file() => Some(data),
        _ => None,
    }
}

/// The amlogic backup root: backup/capsula-mini-amlogic/ (per-model layout —
/// serial numbers from different platforms may collide).
fn backup_root() -> PathBuf {
    Path::new("backup").join(Model::CapsulaMiniAmlogic.name())
}

/// Raise a session: catch the 1b8e:c003 window (open the device
/// directly on every pass — one bus enumeration per attempt, no
/// presence check), identify immediately, prime (a sacrificial
/// `echo`), require the TPL stage (burning commands exist only in the
/// u-boot gadget; the Mini's BootROM is password-locked and useless
/// for the scenario). "No device" = an empty bus; other errors
/// accumulate into a budget — a persistent failure (usually a driver)
/// surfaces instead of an endless loop.
pub fn bring_up(
    deadline: Option<Duration>,
    progress: &dyn Fn(jb_core::progress::Progress),
) -> Result<AmlogicSession<NusbTransport>> {
    bring_up_inner(deadline, progress, None)
}

fn bring_up_inner(
    deadline: Option<Duration>,
    progress: ProgressFn,
    mut wait: Option<DeviceWait>,
) -> Result<AmlogicSession<NusbTransport>> {
    let start = Instant::now();
    let mut open_failures = 0u32;
    let mut seen = false;
    loop {
        if let Some(wait) = &wait {
            wait.check()?;
        }
        match open_and_identify(progress) {
            Ok((session, soc)) => {
                require_tpl(&soc)?;
                if let Some(wait) = wait {
                    wait.finish(progress)?;
                }
                return Ok(session);
            }
            Err(amlogic::Error::DeviceNotFound) => {
                if seen {
                    log::info!("usb: 1b8e:c003 пропал (+{}мс)", start.elapsed().as_millis());
                    seen = false;
                }
                wait.get_or_insert_with(|| DeviceWait::begin(POWER_CYCLE, progress));
                std::thread::sleep(RETRY_PAUSE);
            }
            Err(e @ amlogic::Error::MultipleDevices) => {
                bail!("{e}: подключите ровно одну колонку");
            }
            Err(e) => {
                if !seen {
                    log::info!(
                        "usb: 1b8e:c003 появился (+{}мс)",
                        start.elapsed().as_millis()
                    );
                    seen = true;
                }
                open_failures += 1;
                if open_failures >= MAX_OPEN_FAILURES {
                    bail!(
                        "устройство Amlogic на шине есть, но не открывается: {e}.\n  \
                         на Windows переведите 1b8e:c003 на WinUSB вручную (Zadig, \
                         см. DRIVER-SETUP.txt); macOS/Linux — проверьте права \
                         (udev-правило из архива)"
                    );
                }
                log::warn!(
                    "open/identify не удался ({e}) (+{}мс); пробую ещё",
                    start.elapsed().as_millis()
                );
            }
        }
        if let Some(d) = deadline
            && start.elapsed() >= d
        {
            bail!("колонка Amlogic не появилась на шине (--wait)");
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Open the device and identify it: identify before any pause (the
/// prime briefly retries an unavailable bulk channel, and the BootROM
/// has no burning channel at all). The first bulkcmd of a session may
/// lose its first bytes (flasher.sh prime_bulk) — the sacrificial
/// command wastes them; its failure = a dead pipe, continuing is
/// pointless (the session would die on the first status anyway).
pub fn open_and_identify(
    progress: &dyn Fn(jb_core::progress::Progress),
) -> amlogic::Result<(AmlogicSession<NusbTransport>, amlogic::SocId)> {
    let t = Instant::now();
    let mut s = AmlogicSession::open()?;
    let opened = t.elapsed();
    let soc = s.identify_and_prime()?;
    log::info!("amlogic: open +{opened:?}, identify +{:?}", t.elapsed());
    progress(jb_core::progress::Progress::Step(format!(
        "amlogic download device: {soc}"
    )));
    Ok((s, soc))
}

/// Burning commands (store/download/upload/env) exist only in the
/// u-boot gadget; the BootROM answers bulkcmds with silence.
pub fn require_tpl(soc: &amlogic::SocId) -> Result<()> {
    if soc.stage() != amlogic::Stage::Tpl {
        bail!(
            "устройство в стадии {} — storage-команды доступны только из \
             u-boot-гаджета; передёрните питание колонки, чтобы поймать её \
             download-окно",
            soc.stage().label()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{PARTITIONS, bbt_raw_with, mini_dtb, mini_env, store_size, test_env};
    use amlogic::bbt::BLOCK_FACTORY_BAD;
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    fn test_live() -> LiveLayout {
        LiveLayout {
            source: LayoutSource::Device,
            bbt: BadBlockTable::empty(),
            partitions: vec![ResolvedPartition {
                name: "data".into(),
                off: 0,
                physical_size: 0x10_0000,
                logical_size: 0x10_0000,
            }],
        }
    }

    #[test]
    fn restore_items_must_match_exact_checked_manifest_size() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("08_data.img");
        let mut live = test_live();
        let bytes = vec![0; live.partitions[0].logical_size as usize];
        std::fs::write(&image, &bytes).unwrap();
        let size = bytes.len() as u64;
        let mut item = RestoreItem {
            partition: "data".into(),
            image: image.clone(),
            size,
            sha256: hex::encode(Sha256::digest(&bytes)),
        };
        let plan = RestorePlan {
            bbt: live.bbt.clone(),
            images: vec![item.clone()],
        };
        let load = |live: &LiveLayout, item: &RestoreItem| {
            plan.load(live, std::slice::from_ref(item)).map(|_| ())
        };
        load(&live, &item).unwrap();
        item.size -= 2048;
        assert!(load(&live, &item).is_err());
        item.size = size;
        item.image = dir.path().join("other.img");
        assert!(load(&live, &item).is_err());
        item.image = image.clone();
        live.bbt = BadBlockTable::parse_rsv(&bbt_raw_with(&[(200, BLOCK_FACTORY_BAD)])).unwrap();
        assert!(load(&live, &item).is_err());
        live.bbt = plan.bbt.clone();
        std::fs::write(&image, vec![42; size as usize]).unwrap();
        assert!(
            load(&live, &item)
                .unwrap_err()
                .to_string()
                .contains("SHA256")
        );
        std::fs::write(&image, [0; 2048]).unwrap();
        assert!(load(&live, &item).is_err());
    }

    #[test]
    fn preflight_classifies_only_transport_loss_as_window() {
        assert!(matches!(
            classify_amlogic_error(amlogic::Error::Usb("gone".into()), "t"),
            PreflightError::Window(_)
        ));
        assert!(matches!(
            classify_amlogic_error(amlogic::Error::CommandFailed("failed:".into()), "t"),
            PreflightError::Fatal(_)
        ));
        let wrapped = anyhow::Error::new(amlogic::Error::Usb("gone".into())).context("ctx");
        assert!(matches!(
            classify_anyhow_error(wrapped, "t"),
            PreflightError::Window(_)
        ));
    }

    struct ScriptedSession {
        name: &'static str,
        events: Rc<RefCell<Vec<String>>>,
        env: VecDeque<anyhow::Result<Vec<u8>>>,
        bbts: VecDeque<amlogic::Result<Vec<u8>>>,
        dtbs: VecDeque<amlogic::Result<Vec<u8>>>,
        sizes: VecDeque<amlogic::Result<usize>>,
        boot_magic: VecDeque<amlogic::Result<bool>>,
    }

    impl ScriptedSession {
        fn new(name: &'static str, events: Rc<RefCell<Vec<String>>>) -> Self {
            ScriptedSession {
                name,
                events,
                env: VecDeque::new(),
                bbts: VecDeque::new(),
                dtbs: VecDeque::new(),
                sizes: VecDeque::new(),
                boot_magic: VecDeque::new(),
            }
        }
        fn record(&self, what: &str) {
            self.events
                .borrow_mut()
                .push(format!("{}:{what}", self.name));
        }
        fn script_layout(&mut self, bad: &[(u32, u8)], data_size: usize) {
            self.bbts.push_back(Ok(bbt_raw_with(bad)));
            self.dtbs.push_back(Ok(mini_dtb()));
            for (name, _) in PARTITIONS {
                self.sizes.push_back(Ok(store_size(name, data_size)));
            }
        }
    }

    impl PreflightSession for ScriptedSession {
        fn preflight_bbt(&mut self) -> amlogic::Result<Vec<u8>> {
            self.record("bbt");
            self.bbts
                .pop_front()
                .unwrap_or_else(|| panic!("{}: unexpected bbt call", self.name))
        }

        fn preflight_dtb(&mut self, slot: &str) -> amlogic::Result<Vec<u8>> {
            self.record(&format!("dtb:{slot}"));
            self.dtbs
                .pop_front()
                .unwrap_or_else(|| panic!("{}: unexpected dtb call", self.name))
        }

        fn preflight_boot_magic(
            &mut self,
            _: &BadBlockTable,
            _: &ResolvedPartition,
        ) -> amlogic::Result<bool> {
            self.boot_magic
                .pop_front()
                .expect("unexpected boot page read")
        }

        fn preflight_size(&mut self, name: &str, max_physical: u32) -> amlogic::Result<usize> {
            self.record(&format!("size:{name}:{max_physical:#x}"));
            self.sizes
                .pop_front()
                .unwrap_or_else(|| panic!("{}: unexpected size call", self.name))
        }

        fn preflight_env(&mut self) -> anyhow::Result<Vec<u8>> {
            self.record("env");
            self.env
                .pop_front()
                .unwrap_or_else(|| panic!("{}: unexpected env call", self.name))
        }
    }

    #[test]
    fn unknown_boot_never_uses_a_stale_dtb_or_allows_normal_operations() {
        for cmd in [
            None,
            Some(""),
            Some("run custom_boot"),
            Some("run storeboot; reset"),
        ] {
            let raw = mini_env("0123456789ABCDEF", cmd);
            let mut s = ScriptedSession::new("probe", Rc::default());
            s.script_layout(&[(219, BLOCK_FACTORY_BAD)], 0x4de_0000);
            let Ok(live) = live_layout_once_with(&raw, &mut s) else {
                panic!("expected recovery for {cmd:?}")
            };
            assert_eq!(s.dtbs.len(), 1, "unexpected imgread for {cmd:?}");
            assert!(s.sizes.is_empty());
            assert_eq!(live.partition("boot_b").unwrap().off, 0x222_0000);
            let error = live.require_current().unwrap_err();
            assert!(error.is::<jb_core::firmware::RecoveryAvailable>());
        }
    }

    #[test]
    fn recovery_requires_a_verified_mini_and_consistent_store_sizes() {
        let raw = mini_env("0123456789ABCDEF", Some("run custom_boot"));
        let probe = |raw: &[u8], data_size| {
            let mut s = ScriptedSession::new("probe", Rc::default());
            s.script_layout(&[(219, BLOCK_FACTORY_BAD)], data_size);
            s.dtbs.clear();
            live_layout_once_with(raw, &mut s)
        };
        assert!(matches!(
            probe(&raw, 0x4e0_0000),
            Err(PreflightError::Fatal(_))
        ));
        let mut foreign = raw;
        let i = foreign.windows(7).position(|w| w == b"GPIOZ_4").unwrap();
        foreign[i] = b'X';
        assert!(matches!(
            probe(&foreign, 0x4de_0000),
            Err(PreflightError::Fatal(_))
        ));
    }

    #[test]
    fn inactive_dtb_does_not_authorize_reading_the_active_system() {
        let raw = mini_env("0123456789ABCDEF", Some("run storeboot"));
        let mut s = ScriptedSession::new("probe", Rc::default());
        s.script_layout(&[], 0x4e0_0000);
        s.dtbs
            .push_front(Err(amlogic::Error::MissingDtb("boot_b".into())));
        s.boot_magic.push_back(Ok(false));
        let Ok(live) = live_layout_once_with(&raw, &mut s) else {
            panic!("expected recovery with only an inactive DTB")
        };
        assert_eq!(live.source, LayoutSource::Recovery);
    }

    #[test]
    fn missing_boot_images_are_distinct_from_usb_loss_and_foreign_dtb() {
        use crate::test_support::dtb_with_fip_size;
        let raw = mini_env("0306629AC6F0EF55", Some("run storeboot"));
        let probe = |first, header| {
            let mut s = ScriptedSession::new("probe", Rc::default());
            s.script_layout(&[], 0x4e0_0000);
            s.boot_magic = VecDeque::from([header, Ok(false)]);
            s.dtbs = VecDeque::from([first, Err(amlogic::Error::MissingDtb("boot_a".into()))]);
            live_layout_once_with(&raw, &mut s)
        };
        let missing = || Err(amlogic::Error::MissingDtb("boot_b".into()));
        assert!(matches!(
            probe(missing(), Ok(true)),
            Err(PreflightError::Fatal(_))
        ));
        assert!(matches!(
            probe(
                missing(),
                Err(amlogic::Error::CommandFailed("failed:".into()))
            ),
            Err(PreflightError::Fatal(_))
        ));
        let probe = |first| probe(first, Ok(false));
        let Ok(target) = probe(missing()) else {
            panic!("no offer")
        };
        assert_eq!(target.source, LayoutSource::Recovery);
        assert!(matches!(
            probe(Err(amlogic::Error::Usb("gone".into()))),
            Err(PreflightError::Window(_))
        ));
        assert!(matches!(
            probe(Err(amlogic::Error::InvalidResponse("mismatch".into()))),
            Err(PreflightError::Fatal(_))
        ));
        assert!(matches!(
            probe(Ok(dtb_with_fip_size(0x10_0000))),
            Err(PreflightError::Fatal(_))
        ));
        assert!(matches!(
            probe(Ok(mini_dtb())),
            Ok(LiveLayout {
                source: LayoutSource::Device,
                ..
            })
        ));
    }

    #[test]
    fn backup_retry_without_a_session_requests_power_cycle_before_usb_access() {
        let mut platform = Amlogic::new();
        platform.env_raw = Some(test_env("0306629AC6F0EF55"));
        for previous in [None, Some(test_live())] {
            platform.last_live = previous;
            let asked = Cell::new(false);
            let result = platform.ensure_backup(false, &|event| {
                let jb_core::progress::Progress::WaitingForDevice { hint, wait } = event else {
                    panic!("expected a reconnect prompt");
                };
                assert!(hint.contains("питание колонки"));
                assert!(hint.contains("USB-кабель"));
                assert!(wait.cancel());
                asked.set(true);
            });
            assert!(asked.get());
            assert_eq!(result.err().unwrap().to_string(), "прервано пользователем");
            assert!(platform.session.is_none());
        }
    }

    #[test]
    fn reconnect_rejects_a_changed_boot_slot_before_resuming_writes() {
        let env = |slot| {
            crate::test_support::env_bytes(&format!(
                "deviceid=0306629AC6F0EF55\nactive_slot=_{slot}\n"
            ))
        };
        let mut fresh = ScriptedSession::new("fresh", Rc::default());
        fresh.env.push_back(Ok(env('b')));
        assert!(matches!(
            verify_reconnect_identity_bbt_with(&env('a'), &mut fresh, Some(&BadBlockTable::empty())),
            Err(PreflightError::Fatal(e)) if e.to_string().contains("слот A")
        ));
    }

    #[test]
    fn preflight_after_dropped_session_rechecks_identity_and_previous_layout() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let env = test_env("0306629AC6F0EF55");
        let mut initial = ScriptedSession::new("first", events.clone());
        initial.script_layout(&[], 0x4e0_0000);
        let mut last_live = None;
        preflight_live_layout_loop(&mut Some(initial), &env, &mut last_live, &mut || {
            panic!("unexpected reconnect")
        })
        .unwrap();
        events.borrow_mut().clear();
        let mut fresh = ScriptedSession::new("fresh", events.clone());
        fresh.env.push_back(Ok(env.clone()));
        fresh.bbts.push_back(Ok(bbt_raw_with(&[])));
        fresh.script_layout(&[], 0x4e0_0000);
        let mut pending = Some(fresh);
        let mut slot = None;
        preflight_live_layout_loop(&mut slot, &env, &mut last_live, &mut || {
            Ok(pending.take().expect("expected one power cycle"))
        })
        .unwrap();
        assert_eq!(slot.unwrap().name, "fresh");
        assert_eq!(
            &events.borrow()[..3],
            ["fresh:env", "fresh:bbt", "fresh:bbt"]
        );
    }

    #[test]
    fn preflight_retries_transient_env_verify_before_any_layout_read() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let env_raw = test_env("0306629AC6F0EF55");
        let mut initial = ScriptedSession::new("initial", events.clone());
        initial
            .bbts
            .push_back(Err(amlogic::Error::Usb("window expired".into())));
        let mut transient = ScriptedSession::new("transient", events.clone());
        transient
            .env
            .push_back(Err(anyhow::Error::new(amlogic::Error::Usb(
                "env window expired".into(),
            ))));
        let mut good = ScriptedSession::new("good", events.clone());
        good.env.push_back(Ok(env_raw.clone()));
        good.script_layout(&[], 0x4e0_0000);
        let mut pending = VecDeque::from([transient, good]);
        let mut reconnects = 0u32;
        let mut reconnect = || -> Result<ScriptedSession> {
            reconnects += 1;
            Ok(pending.pop_front().expect("unexpected reconnect"))
        };
        let mut slot = Some(initial);
        let mut last_live = None;
        let live = preflight_live_layout_loop(&mut slot, &env_raw, &mut last_live, &mut reconnect)
            .unwrap();
        assert_eq!(reconnects, 2);
        assert_eq!(slot.as_ref().unwrap().name, "good");
        assert_eq!(last_live.as_ref().unwrap().bbt, live.bbt);

        let events = events.borrow();
        assert!(
            !events
                .iter()
                .any(|e| e.starts_with("transient:") && e != "transient:env"),
            "{events:?}"
        );
        let pos = |needle: &str| {
            events
                .iter()
                .position(|e| e == needle)
                .unwrap_or_else(|| panic!("missing {needle}: {events:?}"))
        };
        let env_pos = pos("good:env");
        let bbt_pos = pos("good:bbt");
        let dtb_pos = pos("good:dtb:boot_a");
        assert!(env_pos < bbt_pos && bbt_pos < dtb_pos, "{events:?}");
        assert!(events.iter().any(|e| e.starts_with("good:size:data:")));
    }

    #[test]
    fn preflight_foreign_serial_fatal_drops_unverified_session() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let env_raw = test_env("0306629AC6F0EF55");
        let mut initial = ScriptedSession::new("initial", events.clone());
        initial
            .bbts
            .push_back(Err(amlogic::Error::Usb("window expired".into())));
        let mut foreign = ScriptedSession::new("foreign", events.clone());
        foreign.env.push_back(Ok(test_env("FFFFFFFFFFFFFFFF")));
        let mut pending = VecDeque::from([foreign]);
        let mut reconnect = || -> Result<ScriptedSession> {
            Ok(pending.pop_front().expect("unexpected reconnect"))
        };
        let mut slot = Some(initial);
        let mut last_live = None;
        let err = preflight_live_layout_loop(&mut slot, &env_raw, &mut last_live, &mut reconnect)
            .unwrap_err();
        assert!(err.to_string().contains("другая колонка"), "{err}");
        assert!(
            slot.is_none(),
            "unverified foreign session must not remain in the slot"
        );
        let after_failure = events.borrow().clone();
        assert!(after_failure.iter().any(|e| e == "foreign:env"));
        assert!(
            !after_failure.iter().any(|e| e.starts_with("foreign:bbt")
                || e.starts_with("foreign:dtb")
                || e.starts_with("foreign:size")),
            "layout must not be read before serial verification: {after_failure:?}"
        );
        // A new command must wait for another connection and verify it
        // before any layout read. Never reuse the foreign session.
        let mut original = ScriptedSession::new("original", events.clone());
        original.env.push_back(Ok(env_raw.clone()));
        original.script_layout(&[], 0x4e0_0000);
        let mut pending = Some(original);
        preflight_live_layout_loop(&mut slot, &env_raw, &mut last_live, &mut || {
            Ok(pending.take().expect("expected one fresh connection"))
        })
        .unwrap();
        assert_eq!(slot.unwrap().name, "original");
        assert_eq!(events.borrow()[after_failure.len()], "original:env");
    }

    #[test]
    fn preflight_rejects_bbt_change_before_replacing_last_live() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let env_raw = test_env("0306629AC6F0EF55");
        let old_bbt = BadBlockTable::empty();
        let mut last_live = Some(LiveLayout {
            source: LayoutSource::Device,
            bbt: old_bbt.clone(),
            partitions: vec![],
        });
        let mut session = ScriptedSession::new("fresh", events.clone());
        session.script_layout(&[(290, BLOCK_FACTORY_BAD)], 0x4de_0000);
        let mut slot = Some(session);
        let mut no_reconnect = || -> Result<ScriptedSession> { panic!("unexpected reconnect") };
        let err =
            preflight_live_layout_loop(&mut slot, &env_raw, &mut last_live, &mut no_reconnect)
                .unwrap_err();
        assert!(err.to_string().contains("BBT изменился"), "{err}");
        assert_eq!(
            last_live.as_ref().unwrap().bbt,
            old_bbt,
            "last_live must not be replaced on BBT mismatch"
        );
    }

    #[test]
    fn capture_progress_resets_stalls_and_returns_the_last_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mut slot = Some(1);
        let report = run_capture_loop(
            &mut slot,
            tmp.path(),
            |window, dir| {
                match *window {
                    3 => std::fs::write(dir.join("data.img.partial"), [1])?,
                    6 => {
                        return Ok(Pass::Done(BackupReport {
                            path: dir.to_owned(),
                            status: Status::Complete,
                        }));
                    }
                    _ => {}
                }
                Ok(Pass::Interrupted("window expired".into()))
            },
            |previous| Ok(previous + 1),
        )
        .unwrap();
        assert_eq!(report.path, tmp.path());
        assert_eq!(slot, Some(6));
    }

    #[test]
    fn stalled_capture_drops_the_unverified_session_before_the_next_command() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env("0306629AC6F0EF55");
        let OpenedCapture::Run(dir) = capture::open_or_start(tmp.path(), &env).unwrap() else {
            panic!("new capture expected");
        };
        // A dead transport cannot read the environment to confirm serial.
        let expired = || AmlogicSession::new(amlogic::MockTransport::default(), 0x81, 2);
        let mut slot = Some(expired());
        let mut reconnects = 0;
        let err = run_capture_loop(
            &mut slot,
            &dir,
            |s, dir| capture::capture_pass(s, dir, &|_| {}),
            |_| {
                reconnects += 1;
                Ok(expired())
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("стоит на месте"), "{err}");
        assert_eq!(reconnects, 2);
        assert!(slot.is_none());

        let err = run_capture_loop(
            &mut slot,
            &dir,
            |_, _| panic!("must not reuse the session"),
            |_| panic!("no session to reconnect"),
        )
        .unwrap_err();
        assert!(err.is::<DeviceDisconnected>());
    }
}

#[cfg(test)]
#[path = "nand_roundtrip.rs"]
mod nand_roundtrip;
