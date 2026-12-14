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

use crate::capture::{self, BackupReport, NORMAL_PARTITIONS, OpenedCapture, Pass, Status};
use crate::env;
use crate::write::{WriteState, write_data_pass};
use amlogic::bbt::{BadBlockTable, ResolvedPartition};
use amlogic::{AmlogicSession, NusbTransport, Transport};
use anyhow::{Context, Result, anyhow, bail};
use jb_core::backend::{Backend, ConnectError};
use jb_core::config::Config;
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::overlay::OverlayFile;
use jb_core::progress::ProgressFn;
use jb_core::scenario::{BackupState, Platform, Prepared, RestoreItem};
use jb_core::session::Identity;
use std::collections::{BTreeMap, HashSet};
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

/// Live validated layout: the BBT (as read from this session), the
/// DTB-resolved physical partitions, and the verified relation between
/// resolved logical capacities and `store size` for every normal
/// partition.
#[derive(Clone, Debug)]
struct LiveLayout {
    bbt: BadBlockTable,
    partitions: Vec<ResolvedPartition>,
}

enum PreflightError {
    Window(anyhow::Error),
    Fatal(anyhow::Error),
}

fn is_window_amlogic_error(err: &amlogic::Error) -> bool {
    matches!(
        err,
        amlogic::Error::Usb(_)
            | amlogic::Error::DeviceNotFound
            | amlogic::Error::PartialRead { .. }
    )
}

fn classify_amlogic_error(err: amlogic::Error, what: &str) -> PreflightError {
    let window = is_window_amlogic_error(&err);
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
            .is_some_and(is_window_amlogic_error)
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
}

fn is_allowed_partition(name: &str) -> bool {
    amlogic::PARTITIONS.iter().any(|(n, _, _)| *n == name)
        && !amlogic::nand::RESERVED.iter().any(|(n, _, _)| *n == name)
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
    let mut s = session
        .take()
        .ok_or_else(|| anyhow!("устройство не подключено"))?;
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
                    // may have failed before deviceid verification.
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

/// Result of driving an already-opened capture directory.
enum BackupRun {
    AlreadyDone(BackupReport),
    Captured(BackupReport),
}

/// Continue an opened backup directory: Done leaves the session slot
/// untouched, Run hands the existing slot to run_capture_loop (never
/// taking it twice).
fn drive_opened_capture<S, P, R>(
    session: &mut Option<S>,
    opened: OpenedCapture,
    pass: P,
    reconnect: R,
) -> Result<BackupRun>
where
    P: FnMut(&mut S, &Path) -> Result<Pass>,
    R: FnMut(S) -> Result<S>,
{
    match opened {
        OpenedCapture::Done(report) => Ok(BackupRun::AlreadyDone(report)),
        OpenedCapture::Run(path) => {
            let report = run_capture_loop(session, &path, pass, reconnect)?;
            Ok(BackupRun::Captured(report))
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
                    return Err(e).context("съём окружения (identity)");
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
    _s: AmlogicSession<NusbTransport>,
    progress: &dyn Fn(jb_core::progress::Progress),
) -> Result<AmlogicSession<NusbTransport>> {
    manual_reconnect(progress)
}

/// The manual re-entry: ask for a power cycle, wait for the board to
/// leave the bus (a dying gadget still hangs around and breaks the
/// bring-up open budget), then catch a fresh window.
fn manual_reconnect(
    progress: &dyn Fn(jb_core::progress::Progress),
) -> Result<AmlogicSession<NusbTransport>> {
    log::info!(
        "Выключите и снова включите питание колонки — USB-кабель не \
         трогайте; я поймаю её на шине."
    );
    let mut reminder = Instant::now();
    while amlogic::present().unwrap_or(false) {
        if reminder.elapsed() >= Duration::from_secs(30) {
            log::warn!("...плата всё ещё на шине: выдерните питание колонки и вставьте обратно");
            reminder = Instant::now();
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    bring_up(None, progress)
}

/// The identity read from the u-boot environment keys the capture
/// directory; the environment is read from the device exactly once per
/// run (at connect, before the directory opens) and is recorded into
/// the capture, so a resume after a tool restart keeps the same
/// directory. A directory holding someone else's environment is
/// rejected (`capture::open_or_start`).
pub struct Amlogic {
    config: Config,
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
    /// Exact image sizes from the verified manifest, cached between
    /// restore_set and write_restore.
    verified_restore_sizes: Option<BTreeMap<String, u64>>,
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
            verified_restore_sizes: None,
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
        self.verified_restore_sizes = None;
        let s = bring_up(wait, progress)?;
        // identity: the environment before anything else; a session
        // death at this step is a normal re-entry, this is still only
        // the first window
        let (s, env_raw) = capture_env(s, progress)?;
        let deviceid = capture::device_id(&env_raw).context("съём окружения (identity)")?;
        log::info!("deviceid колонки: {deviceid}");
        self.session = Some(s);
        self.env_raw = Some(env_raw);
        Ok(Identity {
            model: Model::CapsulaMiniAmlogic,
            key: deviceid,
            firstgen: false,
            caveats: vec![],
        })
    }

    fn platform(&mut self) -> &mut dyn Platform {
        self
    }
}

impl Platform for Amlogic {
    fn ensure_backup(&mut self, no_backup: bool, progress: ProgressFn) -> Result<Prepared> {
        let env_raw = self
            .env_raw
            .clone()
            .ok_or_else(|| anyhow!("устройство не подключено"))?;
        self.verified_restore_sizes = None;
        // The live validated layout/BBT is required on every flow,
        // including --no-backup and an already-finished backup: never
        // fall back to the hardcoded nominal map. Preflight retries
        // after a reconnect if the USB window expired while idle.
        self.preflight_live_layout(progress)?;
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
        let run = drive_opened_capture(
            &mut self.session,
            opened,
            |s, dir| capture::capture_pass(s, dir, progress).context("проход захвата Amlogic"),
            |s| reconnect_window(s, progress).context("перезаход в окно после исчерпания"),
        )?;
        match run {
            BackupRun::AlreadyDone(report) => {
                log::info!(
                    "бэкап уже есть в {} — дамп пропускаю (удалите каталог, \
                     чтобы снять заново)",
                    report.path.display()
                );
                let status = report.status;
                self.capture = Some((report.path.clone(), status));
                Ok(Prepared {
                    base: capture_base(&report),
                    dumped: false,
                    dir: Some(report.path),
                    complete: matches!(status, Status::Complete),
                })
            }
            BackupRun::Captured(report) => {
                let status = report.status;
                let path = report.path.clone();
                let complete = matches!(status, Status::Complete);
                self.capture = Some((path.clone(), status));
                Ok(Prepared {
                    base: capture_base(&report),
                    dumped: true,
                    dir: Some(path),
                    complete,
                })
            }
        }
    }

    fn backup_state(&self) -> BackupState {
        let Some(env_raw) = &self.env_raw else {
            return BackupState::None;
        };
        let Ok(deviceid) = capture::device_id(env_raw) else {
            return BackupState::None;
        };
        // The v2 manifest metadata first (no hashing here — the
        // checksum pass runs in ensure_backup); unfinished directories
        // are surfaced through the schema-2 checkpoint status.
        match jb_core::backup_catalog::open(
            Path::new("backup"),
            Model::CapsulaMiniAmlogic,
            &deviceid,
        ) {
            Some(e) if e.manifest.status == jb_core::backup_catalog::Status::Complete => {
                BackupState::Verified { dir: e.dir }
            }
            Some(e) => BackupState::Unusable {
                dir: e.dir,
                why: if e.manifest.notes.is_empty() {
                    vec!["захват снят с оговорками".into()]
                } else {
                    e.manifest.notes
                },
            },
            None => match capture::peek_status(&backup_root(), &deviceid) {
                Some((dir, Status::Running)) => BackupState::Unusable {
                    dir,
                    why: vec!["захват не завершён — продолжится при следующей операции".into()],
                },
                Some((dir, Status::Failed)) => BackupState::Unusable {
                    dir,
                    why: vec!["прошлый захват упал — удалите каталог".into()],
                },
                _ => BackupState::None,
            },
        }
    }

    fn data_size(&mut self, _progress: ProgressFn) -> Result<u64> {
        // The jailbreak-only base gate: a capture with bad blocks that
        // lost the data partition cannot become the base of a new
        // image. The backup-only flow tolerates it (report_backup says
        // so), so the gate lives here, not in prepare.
        if let Some((path, Status::Warnings)) = &self.capture
            && !path.join(capture::image_file("data")).is_file()
        {
            bail!(
                "раздел data прочитан не полностью (бед-блоки) — \
                     строить образ поверх неполного дампа нельзя. \
                     Повторите запуск (бед-блок может уйти с перечётом \
                     логической ёмкости) или используйте \
                     --format-userdata/--no-backup"
            );
        }
        let live = self.preflight_live_layout(_progress)?;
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
            "оверлей adbd на чистый ubifs (--no-backup: бэкап не снимался, \
             текущее содержимое теряется)"
                .into()
        } else if fresh {
            "оверлей adbd на чистый ubifs (--format-userdata, содержимое теряется)".into()
        } else {
            "оверлей adbd поверх захвата, содержимое сохраняется".into()
        }
    }

    fn describe_restore(&self) -> String {
        "все целые разделы из верифицированного захвата (AML-reserved и \
         окружение device-уникальны и не прошиваются) — оверлей \
         джейлбрейка и всё, что записано после захвата, будет затёрто"
            .into()
    }

    fn build_data_image(
        &self,
        base: Option<&Path>,
        out: &Path,
        size: u64,
        files: &[OverlayFile],
        progress: ProgressFn,
    ) -> Result<()> {
        crate::data_image::build_image(base, out, size, files, progress)
            .context("не удалось собрать образ раздела data с оверлеем")
    }

    fn write_data_image(&mut self, image: &Path, progress: ProgressFn) -> Result<()> {
        self.write_partition_windowed("data", image, progress)
    }

    fn restore_set(&mut self) -> Result<(Vec<RestoreItem>, Vec<String>)> {
        let env_raw = self
            .env_raw
            .clone()
            .ok_or_else(|| anyhow!("устройство не подключено"))?;
        let deviceid = capture::device_id(&env_raw)?;
        let entry = jb_core::backup_catalog::open(
            Path::new("backup"),
            Model::CapsulaMiniAmlogic,
            &deviceid,
        )
        .ok_or_else(|| {
            anyhow!(
                "восстановление невозможно: нет верифицированного захвата {} \
                     для этой колонки; сначала снимите его — capsula-jb backup",
                deviceid
            )
        })?;
        // The schema manifest must pass full BBT/layout/checksum
        // verification (legacy bad-block captures are rejected here).
        let manifest_sizes = capture::verified_image_sizes(&entry.dir)
            .context("захват не прошёл проверку разметки/BBT/SHA256 — снимите его заново")?;
        entry
            .verify()
            .context("захват не прошёл проверку SHA256 — снимите его заново")?;
        let mut items = Vec::new();
        let mut skipped = Vec::new();
        let mut seen = HashSet::new();
        for img in &entry.manifest.images {
            if !is_allowed_partition(&img.partition) {
                bail!(
                    "захват предлагает недопустимый раздел {:?} — восстановление отменено",
                    img.partition
                );
            }
            if !seen.insert(img.partition.clone()) {
                bail!(
                    "в захвате дублируется раздел {:?} — восстановление отменено",
                    img.partition
                );
            }
            if img.file != capture::image_file(&img.partition) {
                bail!(
                    "в захвате недопустимое имя файла {:?} для раздела {:?} — \
                     восстановление отменено",
                    img.file,
                    img.partition
                );
            }
            // a shortened image (bad blocks) must not be flashed back:
            // writing half a partition corrupts it
            if img.complete {
                let expected = *manifest_sizes.get(&img.partition).ok_or_else(|| {
                    anyhow!(
                        "в проверенном manifest.json нет раздела {:?} — восстановление отменено",
                        img.partition
                    )
                })?;
                if img.size != expected {
                    bail!(
                        "размер образа {:?} в backup.json ({}) не совпал с точным размером \
                         из manifest.json ({expected}) — восстановление отменено",
                        img.partition,
                        img.size
                    );
                }
                let image = entry.dir.join(&img.file);
                let meta = std::fs::metadata(&image)
                    .with_context(|| format!("файл образа {}", image.display()))?;
                if !meta.is_file() || meta.len() != expected {
                    bail!(
                        "образ {} не совпал по размеру с проверенным manifest.json ({expected}) \
                         — восстановление отменено",
                        image.display()
                    );
                }
                items.push(RestoreItem {
                    partition: img.partition.clone(),
                    image,
                    size: expected,
                });
            } else {
                skipped.push(img.partition.clone());
            }
        }
        self.verified_restore_sizes = Some(manifest_sizes);
        Ok((items, skipped))
    }

    fn write_restore(&mut self, items: &[RestoreItem], progress: ProgressFn) -> Result<()> {
        // Validate the live layout and EVERY item's exact manifest size
        // before erasing the first partition. Device-unique AML-reserved
        // areas and the environment are NEVER written.
        let live = self.preflight_live_layout(progress)?;
        let manifest_sizes = match &self.verified_restore_sizes {
            Some(sizes) => sizes.clone(),
            None => {
                let env_raw = self
                    .env_raw
                    .clone()
                    .ok_or_else(|| anyhow!("устройство не подключено"))?;
                let deviceid = capture::device_id(&env_raw)?;
                let entry = jb_core::backup_catalog::open(
                    Path::new("backup"),
                    Model::CapsulaMiniAmlogic,
                    &deviceid,
                )
                .ok_or_else(|| {
                    anyhow!(
                        "восстановление невозможно: нет верифицированного захвата {deviceid} \
                         для этой колонки; сначала снимите его — capsula-jb backup"
                    )
                })?;
                capture::verified_image_sizes(&entry.dir)
                    .context("захват не прошёл проверку разметки/BBT/SHA256 — снимите его заново")?
            }
        };
        let mut s = self
            .session
            .take()
            .ok_or_else(|| anyhow!("устройство не подключено"))?;
        if let Err(e) = self.validate_restore_items(&live, items, &manifest_sizes) {
            self.session = Some(s);
            return Err(e);
        }
        for item in items {
            let rp = live
                .partition(&item.partition)
                .ok_or_else(|| anyhow!("в живой разметке нет раздела {}", item.partition))?
                .clone();
            s = self.write_partition_one(s, &live, &rp, &item.image, progress)?;
        }
        self.session = Some(s);
        Ok(())
    }

    fn finish(&mut self, _progress: ProgressFn) -> Result<()> {
        let mut s = self
            .session
            .take()
            .ok_or_else(|| anyhow!("устройство не поднято"))?;
        // reboot (u-boot reset; the gadget dies mid-status — expected)
        // and wait for the board to leave the bus
        log::info!("перезагружаю колонку...");
        let _ = s.bulk_cmd("reset");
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
        log::info!(
            "готово: data прошит оверлеем adbd. Дождитесь загрузки колонки и \
             проверьте `adb devices` (PID живого Linux-гаджета amlogic-мин \
             инструмент не знает — следим только за 1b8e:c003)."
        );
        Ok(())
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

/// Operations needed for a live-layout preflight, abstracted so the
/// reconnect/verification loop can be regression-tested without USB.
trait PreflightSession {
    fn preflight_bbt(&mut self) -> amlogic::Result<Vec<u8>>;
    fn preflight_dtb(&mut self, slot: &str) -> amlogic::Result<Vec<u8>>;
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

    fn preflight_size(&mut self, name: &str, max_physical: u32) -> amlogic::Result<usize> {
        self.partition_readable_size_bounded(name, max_physical)
    }

    fn preflight_env(&mut self) -> anyhow::Result<Vec<u8>> {
        env::capture_env_raw(self)
    }
}

/// One preflight attempt: read the live DTB and live BBT, validate the
/// platform map and resolve the physical partitions, then verify that
/// every normal partition's `store size` equals its resolved logical
/// capacity. Transport/window losses are classified separately from
/// fatal layout/BBT/store-size mismatches.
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
    let mut last_fatal = None;
    for slot in capture::dtb_slots(Some(env_text)) {
        match s.preflight_dtb(slot) {
            Ok(b) => {
                log::info!("amlogic: таблица разделов из DTB {slot}");
                blob = Some(b);
                break;
            }
            Err(e) => match classify_amlogic_error(e, &format!("чтение DTB {slot}")) {
                PreflightError::Window(e) => return Err(PreflightError::Window(e)),
                PreflightError::Fatal(e) => last_fatal = Some(e),
            },
        }
    }
    let blob = blob.ok_or_else(|| {
        PreflightError::Fatal(
            last_fatal.unwrap_or_else(|| anyhow!("чтение DTB не удалось: нет слота")),
        )
    })?;
    let partitions = capture::resolve_device_layout(&blob, &bbt).map_err(|e| {
        PreflightError::Fatal(e.context("разрешение разметки разделов по DTB и BBT"))
    })?;
    for rp in &partitions {
        if NORMAL_PARTITIONS.contains(&rp.name.as_str()) {
            let readable = s.preflight_size(&rp.name, rp.physical_size).map_err(|e| {
                classify_amlogic_error(e, &format!("запрос логического размера {}", rp.name))
            })?;
            if readable as u32 != rp.logical_size {
                return Err(PreflightError::Fatal(anyhow!(
                    "раздел {}: store size {readable:#x} не совпал с логической \
                     ёмкостью по BBT {:#x} (физическая {:#x})",
                    rp.name,
                    rp.logical_size,
                    rp.physical_size
                )));
            }
        }
    }
    Ok(LiveLayout { bbt, partitions })
}

/// Re-read the environment/deviceid and (when expected) the BBT after
/// a reconnect; used by preflight retry and windowed writes.
fn verify_reconnect_identity_bbt_with<S: PreflightSession>(
    expected_env_raw: &[u8],
    s: &mut S,
    expected_bbt: Option<&BadBlockTable>,
) -> std::result::Result<(), PreflightError> {
    let expected_id = capture::device_id(expected_env_raw)
        .map_err(|e| PreflightError::Fatal(e.context("deviceid сохранённого окружения")))?;
    let fresh_env = s
        .preflight_env()
        .map_err(|e| classify_anyhow_error(e, "съём окружения после переподключения"))?;
    let fresh_id = capture::device_id(&fresh_env)
        .map_err(|e| PreflightError::Fatal(e.context("deviceid после переподключения")))?;
    if fresh_id != expected_id {
        return Err(PreflightError::Fatal(anyhow!(
            "после переподключения на шине другая колонка ({fresh_id} вместо {expected_id}) — \
             продолжать нельзя"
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
/// session is exposed to layout reads only AFTER its deviceid (and a
/// known BBT) has been verified; a fatal verification error drops the
/// unverified session instead of leaving it in the slot for reuse.
fn preflight_live_layout_loop<S: PreflightSession, R>(
    session: &mut Option<S>,
    expected_env_raw: &[u8],
    last_live: &mut Option<LiveLayout>,
    reconnect: &mut R,
) -> Result<LiveLayout>
where
    R: FnMut(S) -> Result<S>,
{
    let mut s = session
        .take()
        .ok_or_else(|| anyhow!("устройство не подключено"))?;
    loop {
        match live_layout_once_with(expected_env_raw, &mut s) {
            Ok(live) => {
                if let Some(previous) = last_live.as_ref()
                    && live.bbt != previous.bbt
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
                log::warn!("предварительная проверка не дожилась (окно?): {e:#} — перезаход");
                s = reconnect(s)?;
                // Verify deviceid (and known BBT) on EVERY fresh session
                // before allowing any layout read; a transient error in
                // verification means reconnect again, never fall through.
                loop {
                    let expected_bbt = last_live.as_ref().map(|l| l.bbt.clone());
                    match verify_reconnect_identity_bbt_with(
                        expected_env_raw,
                        &mut s,
                        expected_bbt.as_ref(),
                    ) {
                        Ok(()) => break,
                        Err(PreflightError::Fatal(e)) => {
                            drop(s);
                            *session = None;
                            return Err(e);
                        }
                        Err(PreflightError::Window(e)) => {
                            log::warn!(
                                "проверка после перезахода не дожилась (окно?): {e:#} — перезаход"
                            );
                            s = reconnect(s)?;
                        }
                    }
                }
            }
        }
    }
}

impl Amlogic {
    /// Preflight the live layout, retrying after reconnect on
    /// transport/window loss only.
    fn preflight_live_layout(&mut self, progress: ProgressFn) -> Result<LiveLayout> {
        let env_raw = self
            .env_raw
            .clone()
            .ok_or_else(|| anyhow!("устройство не подключено"))?;
        let mut reconnect = |s: AmlogicSession<NusbTransport>| reconnect_window(s, progress);
        preflight_live_layout_loop(
            &mut self.session,
            &env_raw,
            &mut self.last_live,
            &mut reconnect,
        )
    }

    /// After a reconnect during a windowed write, verify that the
    /// board is still the same device and its BBT still matches the
    /// one the layout and write runs were computed from.
    fn verify_reconnected(
        &mut self,
        s: &mut AmlogicSession<NusbTransport>,
        live: &LiveLayout,
    ) -> Result<()> {
        let env_raw = self
            .env_raw
            .as_deref()
            .ok_or_else(|| anyhow!("окружение устройства потеряно"))?;
        match verify_reconnect_identity_bbt_with(env_raw, s, Some(&live.bbt)) {
            Ok(()) => Ok(()),
            Err(PreflightError::Window(e)) | Err(PreflightError::Fatal(e)) => {
                Err(e.context("проверка после переподключения"))
            }
        }
    }

    /// Validate every restore item's partition name, uniqueness, exact
    /// manifest size and live resolved capacity BEFORE the first erase.
    fn validate_restore_items(
        &self,
        live: &LiveLayout,
        items: &[RestoreItem],
        manifest_sizes: &BTreeMap<String, u64>,
    ) -> Result<()> {
        let mut seen = HashSet::new();
        for item in items {
            if !is_allowed_partition(&item.partition)
                || amlogic::nand::RESERVED
                    .iter()
                    .any(|(n, _, _)| *n == item.partition)
            {
                bail!(
                    "раздел {:?} нельзя прошивать (reserved или неизвестный)",
                    item.partition
                );
            }
            if !seen.insert(item.partition.as_str()) {
                bail!("раздел {:?} указан в восстановлении дважды", item.partition);
            }
            let checked_size = *manifest_sizes.get(&item.partition).ok_or_else(|| {
                anyhow!(
                    "в проверенном manifest.json нет раздела {:?}",
                    item.partition
                )
            })?;
            if item.size != checked_size {
                bail!(
                    "размер образа {} ({}) не совпал с точным размером из manifest.json \
                     ({checked_size})",
                    item.partition,
                    item.size
                );
            }
            let rp = live
                .partition(&item.partition)
                .ok_or_else(|| anyhow!("в живой разметке нет раздела {}", item.partition))?;
            let meta = std::fs::metadata(&item.image)
                .with_context(|| format!("файл образа {}", item.image.display()))?;
            if !meta.is_file() {
                bail!("образ {} не является файлом", item.image.display());
            }
            let len = meta.len();
            if len != item.size {
                bail!(
                    "размер образа {} ({len}) не совпал с записью захвата ({})",
                    item.image.display(),
                    item.size
                );
            }
            if len == 0 || !len.is_multiple_of(amlogic::nand::PAGE_SIZE as u64) {
                bail!("размер образа {} некратен странице", item.partition);
            }
            if len > rp.logical_size as u64 {
                bail!(
                    "образ {} ({len}) больше живой логической ёмкости раздела ({:#x})",
                    item.partition,
                    rp.logical_size
                );
            }
        }
        Ok(())
    }

    /// One partition write over the live resolved physical range,
    /// reconnecting between windows and re-verifying identity/BBT
    /// after every reconnect. Returns the (possibly new) session.
    fn write_partition_one(
        &mut self,
        mut s: AmlogicSession<NusbTransport>,
        live: &LiveLayout,
        rp: &ResolvedPartition,
        image: &Path,
        progress: ProgressFn,
    ) -> Result<AmlogicSession<NusbTransport>> {
        let partition = rp.name.as_str();
        let image_len = std::fs::metadata(image)?.len() as usize;
        anyhow::ensure!(
            image_len > 0 && image_len.is_multiple_of(amlogic::nand::PAGE_SIZE as usize),
            "{partition}: размер образа некратен странице"
        );
        anyhow::ensure!(
            image_len as u64 <= rp.logical_size as u64,
            "{partition}: образ больше живой логической ёмкости раздела"
        );
        let mut file = std::fs::File::open(image)?;
        log::info!(
            "запись {partition}: {} ({}) — физически {:#x}+{:#x}, логически {:#x}",
            humansize(image_len as u64),
            image.display(),
            rp.off,
            rp.physical_size,
            rp.logical_size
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
            let mut fresh = reconnect_window(s, progress)
                .context("перезаход в окно после исчерпания записи")?;
            self.verify_reconnected(&mut fresh, live)?;
            s = fresh;
        }
        progress(jb_core::progress::Progress::TransferDone {
            name: partition.into(),
        });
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
        let s = self
            .session
            .take()
            .ok_or_else(|| anyhow!("устройство не поднято"))?;
        let s = self.write_partition_one(s, &live, &rp, image, progress)?;
        self.session = Some(s);
        Ok(())
    }
}

/// The capture's data partition as the patch base: published as the
/// numbered image (07_data.img) only when fully read. A Warnings
/// capture with a full data image still serves (short sections are
/// bad blocks elsewhere); a missing one yields None — the
/// jailbreak-only gate in `data_size` then rejects the run.
fn capture_base(report: &BackupReport) -> Option<PathBuf> {
    let data = report.path.join(capture::image_file("data"));
    match report.status {
        Status::Complete => Some(data),
        Status::Warnings if data.is_file() => Some(data),
        _ => None,
    }
}

/// The amlogic backup root: backup/capsule-mini/ (per-model layout —
/// identity keys of different platforms may collide).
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
    let start = Instant::now();
    let mut open_failures = 0u32;
    let mut seen = false;
    let mut hint_shown = false;
    loop {
        match open_and_identify(progress) {
            Ok((session, soc)) => {
                require_tpl(&soc)?;
                return Ok(session);
            }
            Err(amlogic::Error::DeviceNotFound) => {
                if seen {
                    log::info!("usb: 1b8e:c003 пропал (+{}мс)", start.elapsed().as_millis());
                    seen = false;
                    if !hint_shown {
                        log::info!(
                            "окно download-режима закрылось — выключите и снова \
                             включите подключённую колонку, я поймаю следующее"
                        );
                        hint_shown = true;
                    }
                }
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

    fn test_live() -> LiveLayout {
        LiveLayout {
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
        let dir = std::env::temp_dir().join(format!(
            "jb-amlogic-platform-restore-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("08_data.img");
        std::fs::write(&image, vec![0u8; 0x1000]).unwrap();
        let live = test_live();
        let app = Amlogic::new();
        let mut sizes = BTreeMap::new();
        sizes.insert("data".to_string(), 0x1000u64);
        let item = RestoreItem {
            partition: "data".into(),
            image: image.clone(),
            size: 0x1000,
        };
        app.validate_restore_items(&live, std::slice::from_ref(&item), &sizes)
            .unwrap();

        // A size that only fits the logical capacity but differs from
        // the exact checked manifest size is rejected.
        let wrong = RestoreItem {
            partition: "data".into(),
            image: image.clone(),
            size: 0x800,
        };
        let err = app
            .validate_restore_items(&live, std::slice::from_ref(&wrong), &sizes)
            .expect_err("size must match manifest exactly");
        assert!(err.to_string().contains("manifest.json"), "{err}");

        // A manifest size that disagrees with the file length is rejected.
        let mut too_big = sizes.clone();
        too_big.insert("data".to_string(), 0x2000);
        let item_big = RestoreItem {
            partition: "data".into(),
            image: image.clone(),
            size: 0x2000,
        };
        let err = app
            .validate_restore_items(&live, std::slice::from_ref(&item_big), &too_big)
            .expect_err("file length must match");
        assert!(err.to_string().contains("не совпал"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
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
    use amlogic::bbt::{BBT_RSV_LEN, BLOCK_COUNT, BLOCK_FACTORY_BAD};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    struct ScriptedSession {
        name: &'static str,
        events: Rc<RefCell<Vec<String>>>,
        env: VecDeque<anyhow::Result<Vec<u8>>>,
        bbts: VecDeque<amlogic::Result<Vec<u8>>>,
        dtbs: VecDeque<amlogic::Result<Vec<u8>>>,
        sizes: VecDeque<amlogic::Result<usize>>,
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
            }
        }
        fn record(&self, what: &str) {
            self.events
                .borrow_mut()
                .push(format!("{}:{what}", self.name));
        }
        fn script_layout(&mut self, bbt_raw: Vec<u8>) {
            let bbt = BadBlockTable::parse_rsv(&bbt_raw).unwrap();
            let resolved = capture::resolve_device_layout(&mini_dtb(), &bbt).unwrap();
            self.bbts.push_back(Ok(bbt_raw));
            self.dtbs.push_back(Ok(mini_dtb()));
            for rp in resolved {
                if NORMAL_PARTITIONS.contains(&rp.name.as_str()) {
                    self.sizes.push_back(Ok(rp.logical_size as usize));
                }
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

    fn env_bytes(text: &str) -> Vec<u8> {
        let mut data = vec![0u8; amlogic::ENV_SIZE];
        data[..text.len()].copy_from_slice(text.as_bytes());
        data
    }

    fn test_env(id: &str) -> Vec<u8> {
        env_bytes(&format!("bootcmd=run storeboot\ndeviceid={id}\n"))
    }

    fn all_good_bbt() -> Vec<u8> {
        let mut raw = vec![0xFFu8; BBT_RSV_LEN as usize];
        raw[..BLOCK_COUNT].fill(0);
        raw
    }

    fn bbt_with_factory_bad(peb: u32) -> Vec<u8> {
        let mut raw = all_good_bbt();
        raw[peb as usize] = BLOCK_FACTORY_BAD;
        raw
    }

    fn mini_dtb() -> Vec<u8> {
        struct B {
            strings: Vec<u8>,
            st: Vec<u8>,
        }
        impl B {
            fn u32(&mut self, v: u32) {
                self.st.extend_from_slice(&v.to_be_bytes());
            }
            fn stroff(&mut self, s: &str) -> u32 {
                let off = self.strings.len() as u32;
                self.strings.extend_from_slice(s.as_bytes());
                self.strings.push(0);
                off
            }
            fn prop(&mut self, name: &str, value: &[u8]) {
                let off = self.stroff(name);
                self.u32(3);
                self.u32(value.len() as u32);
                self.u32(off);
                self.st.extend_from_slice(value);
                while !self.st.len().is_multiple_of(4) {
                    self.st.push(0);
                }
            }
            fn begin(&mut self, name: &str) {
                self.u32(1);
                self.st.extend_from_slice(name.as_bytes());
                self.st.push(0);
                while !self.st.len().is_multiple_of(4) {
                    self.st.push(0);
                }
            }
            fn end(&mut self) {
                self.u32(2);
            }
            fn build(mut self) -> Vec<u8> {
                self.u32(9);
                let header = 40usize;
                let struct_off = header + 16;
                let total = struct_off + self.st.len() + self.strings.len();
                let mut b = vec![0u8; total];
                let put = |b: &mut Vec<u8>, n: usize, v: u32| {
                    b[n..n + 4].copy_from_slice(&v.to_be_bytes())
                };
                put(&mut b, 0, 0xd00d_feed);
                put(&mut b, 4, total as u32);
                put(&mut b, 8, struct_off as u32);
                put(&mut b, 12, (struct_off + self.st.len()) as u32);
                put(&mut b, 16, header as u32);
                put(&mut b, 20, 17);
                put(&mut b, 24, 16);
                put(&mut b, 32, self.strings.len() as u32);
                put(&mut b, 36, self.st.len() as u32);
                b[struct_off..struct_off + self.st.len()].copy_from_slice(&self.st);
                b[struct_off + self.st.len()..].copy_from_slice(&self.strings);
                b
            }
        }
        let sizes: [u32; 7] = [
            0, 0x20_0000, 0x100_0000, 0x100_0000, 0x400_0000, 0x400_0000, 0,
        ];
        let mut b = B {
            strings: vec![],
            st: vec![],
        };
        b.begin("");
        b.prop("compatible", b"amlogic,meson-axg");
        b.begin("nand-controller@7800");
        b.prop("compatible", b"amlogic,aml_mtd_nand");
        b.prop("fip_size", &capture::FIP_SIZE.to_be_bytes());
        b.begin("nand_partition");
        for (name, size) in NORMAL_PARTITIONS.iter().zip(sizes) {
            b.begin(name);
            b.prop("size", &size.to_be_bytes());
            b.end();
        }
        b.end();
        b.end();
        b.end();
        b.build()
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
        good.script_layout(all_good_bbt());
        let mut pending = VecDeque::from([transient, good]);
        let mut reconnects = 0u32;
        let mut reconnect = |old: ScriptedSession| -> Result<ScriptedSession> {
            assert_eq!(
                old.name,
                if reconnects == 0 {
                    "initial"
                } else {
                    "transient"
                }
            );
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
    fn preflight_foreign_deviceid_fatal_drops_unverified_session() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let env_raw = test_env("0306629AC6F0EF55");
        let mut initial = ScriptedSession::new("initial", events.clone());
        initial
            .bbts
            .push_back(Err(amlogic::Error::Usb("window expired".into())));
        let mut foreign = ScriptedSession::new("foreign", events.clone());
        foreign.env.push_back(Ok(test_env("FFFFFFFFFFFFFFFF")));
        let mut pending = VecDeque::from([foreign]);
        let mut reconnect = |_: ScriptedSession| -> Result<ScriptedSession> {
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
            "layout must not be read before deviceid verification: {after_failure:?}"
        );
        // A subsequent command has no session to reuse and performs no
        // further USB/layout/erase work.
        let mut no_reconnect = |_: ScriptedSession| -> Result<ScriptedSession> {
            panic!("must not reconnect without a session")
        };
        let err =
            preflight_live_layout_loop(&mut slot, &env_raw, &mut last_live, &mut no_reconnect)
                .unwrap_err();
        assert!(err.to_string().contains("не подключено"), "{err}");
        assert_eq!(*events.borrow(), after_failure);
    }

    #[test]
    fn preflight_rejects_bbt_change_before_replacing_last_live() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let env_raw = test_env("0306629AC6F0EF55");
        let old_bbt = BadBlockTable::parse_rsv(&all_good_bbt()).unwrap();
        let mut last_live = Some(LiveLayout {
            bbt: old_bbt.clone(),
            partitions: vec![],
        });
        let mut session = ScriptedSession::new("fresh", events.clone());
        session.script_layout(bbt_with_factory_bad(290));
        let mut slot = Some(session);
        let mut no_reconnect =
            |_: ScriptedSession| -> Result<ScriptedSession> { panic!("unexpected reconnect") };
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
    struct CaptureFakeSession {
        name: &'static str,
        events: Rc<RefCell<Vec<String>>>,
    }

    impl Drop for CaptureFakeSession {
        fn drop(&mut self) {
            self.events.borrow_mut().push(format!("drop:{}", self.name));
        }
    }

    #[test]
    fn capture_stall_drops_unverified_session_after_env_read_failure() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let dir =
            std::env::temp_dir().join(format!("jb-amlogic-platform-stall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut slot = Some(CaptureFakeSession {
            name: "initial",
            events: events.clone(),
        });
        let mut pass_calls = 0u32;
        let mut reconnect_calls = 0u32;
        let mut pass = |s: &mut CaptureFakeSession, _dir: &Path| -> Result<Pass> {
            pass_calls += 1;
            events
                .borrow_mut()
                .push(format!("pass:{pass_calls}:{}", s.name));
            Ok(Pass::Interrupted(if pass_calls == 3 {
                "env read failed before deviceid check".into()
            } else {
                format!("stalled pass {pass_calls}")
            }))
        };
        let mut reconnect = |old: CaptureFakeSession| -> Result<CaptureFakeSession> {
            reconnect_calls += 1;
            events.borrow_mut().push(format!("reconnect:{}", old.name));
            Ok(CaptureFakeSession {
                name: match reconnect_calls {
                    1 => "fresh1",
                    2 => "fresh2",
                    _ => "fresh3",
                },
                events: events.clone(),
            })
        };
        let err = run_capture_loop(&mut slot, &dir, &mut pass, &mut reconnect).unwrap_err();
        assert!(err.to_string().contains("стоит на месте"), "{err}");
        assert!(
            slot.is_none(),
            "unverified session must not remain in self.session"
        );
        assert_eq!(pass_calls, 3);
        assert_eq!(reconnect_calls, 2);
        let after_failure = events.borrow().clone();
        assert!(
            after_failure.contains(&"drop:fresh2".to_string()),
            "{after_failure:?}"
        );
        // The next command has no session to reuse and runs no pass.
        let mut reuse_calls = 0u32;
        let mut unreachable_pass = |_s: &mut CaptureFakeSession, _dir: &Path| -> Result<Pass> {
            reuse_calls += 1;
            Ok(Pass::Done(capture::BackupReport {
                path: dir.clone(),
                status: Status::Complete,
            }))
        };
        let mut unreachable_reconnect = |s: CaptureFakeSession| -> Result<CaptureFakeSession> {
            panic!("must not reconnect: {:?}", s.name)
        };
        let err = run_capture_loop(
            &mut slot,
            &dir,
            &mut unreachable_pass,
            &mut unreachable_reconnect,
        )
        .unwrap_err();
        assert!(err.to_string().contains("не подключено"), "{err}");
        assert_eq!(reuse_calls, 0);
        assert_eq!(*events.borrow(), after_failure);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn opened_capture_run_owns_session_slot_through_capture_pass() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let dir =
            std::env::temp_dir().join(format!("jb-amlogic-platform-opened-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut slot = Some(CaptureFakeSession {
            name: "owned",
            events: events.clone(),
        });
        let mut passes = 0u32;
        let mut pass = |s: &mut CaptureFakeSession, _dir: &Path| -> Result<Pass> {
            passes += 1;
            events
                .borrow_mut()
                .push(format!("pass:{}:{}", passes, s.name));
            Ok(Pass::Done(capture::BackupReport {
                path: dir.clone(),
                status: Status::Complete,
            }))
        };
        let mut reconnect = |s: CaptureFakeSession| -> Result<CaptureFakeSession> {
            panic!("unexpected reconnect: {}", s.name)
        };
        let run = drive_opened_capture(
            &mut slot,
            OpenedCapture::Run(dir.clone()),
            &mut pass,
            &mut reconnect,
        )
        .unwrap();
        let BackupRun::Captured(report) = run else {
            panic!("Run path must produce Captured");
        };
        assert_eq!(report.status, Status::Complete);
        assert_eq!(passes, 1);
        let owned = slot
            .as_ref()
            .expect("Done capture pass must restore the session slot");
        assert_eq!(owned.name, "owned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opened_capture_run_calls_real_capture_pass_and_stalls_without_session() {
        let parent = std::env::temp_dir().join(format!(
            "jb-amlogic-platform-realpass-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        let env_raw = test_env("0306629AC6F0EF55");
        let opened = capture::open_or_start(&parent, &env_raw).unwrap();
        assert!(matches!(opened, OpenedCapture::Run(_)));
        let mut slot = Some(AmlogicSession::new(
            amlogic::MockTransport::new(vec![]),
            0x81,
            0x02,
        ));
        let mut reconnects = 0u32;
        let progress = |_: jb_core::progress::Progress| {};
        let mut reconnect = |_: AmlogicSession<amlogic::MockTransport>| {
            reconnects += 1;
            Ok(AmlogicSession::new(
                amlogic::MockTransport::new(vec![]),
                0x81,
                0x02,
            ))
        };
        let err = drive_opened_capture(
            &mut slot,
            opened,
            |s, dir| capture::capture_pass(s, dir, &progress).context("проход захвата"),
            &mut reconnect,
        )
        .err()
        .expect("three stalled passes must fail");
        assert!(err.to_string().contains("стоит на месте"), "{err}");
        assert_eq!(reconnects, 2);
        assert!(
            slot.is_none(),
            "stalled real capture_pass must not leave a session behind"
        );
        let _ = std::fs::remove_dir_all(&parent);
    }
}
