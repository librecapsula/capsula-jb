//! Device bring-up and pipeline primitives shared by the operations.
//!
//! The production connect (`platform::connect_once`) runs bring-up with
//! [`Goal::UsbPlug`]: the loader persona (330d) identifies the column,
//! then it is reset into MaskROM and OUR usbplug is loaded into RAM
//! from the OTA loader (the RAM-patch address is only known for this
//! build, so the DRAM signatures are always verified). A column that
//! cannot run it — the first generation by its serial, or a batch with
//! an incompatible BootROM (the maskrom→loader hand-off fails on some
//! 0100 units) — comes back as [`BringUpError::FirstGeneration`]: the
//! caller asks the user and re-connects with [`Goal::StockLoader`]
//! over the stock u-boot rockusb loader (330d) alone.
//!
//! The stock loader can read GPT and misc below its 32 MiB read limit.
//! It can write partitions above the limit, with only partial read-back.

use crate::firstgen::{is_batch_0100, is_first_generation};
use jb_core::config::Config;
use jb_core::model::Model;
use jb_core::progress::{DeviceWait, Progress, ProgressFn, WaitTimeout};
use rockusb::loader::{LoaderSession, RESET_SUBCODE_MASKROM};
use rockusb::monitor::{POLL_INTERVAL, wait_download_mode};
use rockusb::{Error as UsbError, LoaderContainer, MaskRomSession, NusbTransport, Transport};
use std::time::{Duration, Instant};

/// Bring-up error. `LoaderRejected`: the usbplug did not start — BootROM
/// silently rejected the loader signature (an unsupported board).
/// `FirstGeneration`: under [`Goal::UsbPlug`] the column cannot run our
/// loader — either the first generation (the serial says so up front) or
/// a batch with an incompatible BootROM (the maskrom→loader hand-off
/// fails on some 0100 units); the only way on is the stock loader, so
/// the caller must ask the user and wait for a 330d re-entry.
/// `UnknownIdentity`: the wait for an identifying stock loader expired.
#[derive(Debug, thiserror::Error)]
pub enum BringUpError {
    #[error("прервано пользователем")]
    Cancelled,
    #[error(transparent)]
    Usb(#[from] rockusb::Error),
    #[error("usbplug не запустился: BootROM отклонил лоадер")]
    LoaderRejected,
    #[error("первое поколение/несовместимый BootROM (S/N {serial}): полный бэкап невозможен")]
    FirstGeneration { serial: String },
    #[error("время ожидания истекло — не удалось прочитать серийный номер в режиме загрузчика")]
    UnknownIdentity,
}

fn wait_error(error: anyhow::Error) -> BringUpError {
    if error.is::<WaitTimeout>() {
        BringUpError::UnknownIdentity
    } else {
        BringUpError::Cancelled
    }
}

#[test]
fn session_wait_deadline_is_not_a_user_cancellation() {
    assert!(matches!(
        wait_error(WaitTimeout.into()),
        BringUpError::UnknownIdentity
    ));
    assert!(matches!(
        wait_error(jb_core::progress::UserCancelled.into()),
        BringUpError::Cancelled
    ));
}

/// The live device session after bring-up.
pub struct BroughtUp<T: Transport> {
    pub session: LoaderSession<T>,
    /// The first identifying stock-loader serial, kept for the entire session.
    pub serial: String,
    /// First-generation mode on the stock loader (gift serial or batch 0100).
    pub firstgen: bool,
}

/// The bus operations bring_up is built on — the seam that keeps the
/// state machine testable without hardware (production: [`UsbBus`]
/// over the rockusb bus helpers).
pub trait Bus {
    type T: Transport;
    /// Best persona on the bus right now (None = no download device).
    fn poll(&mut self) -> rockusb::Result<Option<rockusb::DeviceMode>>;
    /// iSerialNumber of the loader persona (330d), if it is on the bus.
    fn loader_serial(&mut self) -> Option<String>;
    /// Open the exact loader persona just observed on the bus.
    fn open_loader(&mut self, mode: rockusb::DeviceMode)
    -> rockusb::Result<LoaderSession<Self::T>>;
    /// Open the raw MaskROM transport (330e without USB-MSC).
    fn open_maskrom(&mut self) -> rockusb::Result<Self::T>;
    /// Wait for any download persona with debounce; prints the hint.
    fn wait_download_mode(
        &mut self,
        timeout: Option<Duration>,
        hint: &str,
    ) -> rockusb::Result<rockusb::DeviceMode>;
    /// Wait for a specific persona to appear on the bus.
    fn wait_mode(&mut self, mode: rockusb::DeviceMode, timeout: Duration) -> rockusb::Result<()>;
}

/// Normalize the loader-persona serial before checking it. USB
/// string descriptors can carry surrounding whitespace; both the
/// firstgen classification and the backup directory key must see the
/// same trimmed value.
fn normalize_serial(raw: Option<String>) -> String {
    raw.unwrap_or_default().trim().to_string()
}

/// The real bus: thin wrappers over the rockusb global helpers.
pub struct UsbBus;

/// Wait in the current mode. Retrying the whole bring-up after a rebind
/// would lose the serial obtained from 330d and wait for another reset.
fn open_mode(mode: rockusb::DeviceMode) -> rockusb::Result<NusbTransport> {
    let package = match mode {
        rockusb::DeviceMode::Loader => &win_drv::PACKAGE_330D,
        rockusb::DeviceMode::MaskRom | rockusb::DeviceMode::UsbPlug => &win_drv::PACKAGE_330E,
        _ => return Err(UsbError::WrongMode(mode.label())),
    };
    package
        .wait_for_driver(Duration::from_secs(30))
        .map_err(|e| UsbError::Usb(e.to_string()))?;
    NusbTransport::open(&mode)
}

impl Bus for UsbBus {
    type T = NusbTransport;

    fn poll(&mut self) -> rockusb::Result<Option<rockusb::DeviceMode>> {
        rockusb::current_mode()
    }

    fn loader_serial(&mut self) -> Option<String> {
        rockusb::device_serial(&rockusb::DeviceMode::Loader)
    }

    fn open_loader(
        &mut self,
        mode: rockusb::DeviceMode,
    ) -> rockusb::Result<LoaderSession<NusbTransport>> {
        let t = open_mode(mode)?;
        let (ep_in, ep_out) = (t.ep_in, t.ep_out);
        Ok(LoaderSession::new(t, ep_in, ep_out))
    }

    fn open_maskrom(&mut self) -> rockusb::Result<NusbTransport> {
        open_mode(rockusb::DeviceMode::MaskRom)
    }

    fn wait_download_mode(
        &mut self,
        timeout: Option<Duration>,
        hint: &str,
    ) -> rockusb::Result<rockusb::DeviceMode> {
        wait_download_mode(timeout, hint)
    }

    fn wait_mode(&mut self, mode: rockusb::DeviceMode, timeout: Duration) -> rockusb::Result<()> {
        rockusb::monitor::wait_mode(mode, timeout)
    }
}

/// Does this USB serial identify the column? Gadget fallbacks report
/// empty or all-zero strings (the BootROM gadget: "000000000") — those
/// must never become a backup cache key.
fn is_identifying(serial: &str) -> bool {
    !serial.is_empty() && serial.chars().any(|c| c != '0')
}

/// The device can disappear between the worker's USB poll and bring-up.
/// Keep the existing debounced monitor and let the GUI cancel the wait.
fn wait_for_download(
    bus: &mut impl Bus,
    timeout: Option<Duration>,
    hint: &str,
    progress: ProgressFn,
) -> Result<(), BringUpError> {
    let wait = DeviceWait::begin(hint, progress);
    let start = Instant::now();
    loop {
        wait.check().map_err(wait_error)?;
        let slice = Duration::from_millis(250);
        let remaining = timeout.map(|limit| limit.saturating_sub(start.elapsed()));
        let interval = remaining.unwrap_or(slice).min(slice);
        match bus.wait_download_mode(Some(interval), "") {
            Ok(_) => return wait.finish(progress).map_err(wait_error),
            Err(UsbError::DeviceNotFound) => {
                if timeout.is_some_and(|t| start.elapsed() >= t) {
                    return Err(BringUpError::UnknownIdentity);
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// What the caller needs from bring-up. The session persona follows
/// the goal. The first generation never runs our usbplug (its locked
/// BootROM rejects it) — with [`Goal::UsbPlug`] that is an error for
/// the caller to settle with the user, with [`Goal::StockLoader`] the
/// stock loader is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    /// Identity + the below-mask range (GPT at LBA 1, stock WRITE_LBA):
    /// the stock loader (330d) is enough — the degraded (first
    /// generation / incompatible-batch) re-connect.
    /// No MaskROM round-trip or RAM download. Gift speakers and batch
    /// 0100 use the first-generation firmware plan on this path.
    StockLoader(Model),
    /// A session that can read above the stock 32 MiB read mask (the
    /// full dump): our usbplug loaded into RAM. Never degrades on its
    /// own: a first-generation serial or a loader the BootROM refuses
    /// is [`BringUpError::FirstGeneration`] — the caller asks the user
    /// and re-connects with [`Goal::StockLoader`].
    UsbPlug,
}

const LOADER_HINT: &str = "Для чтения серийного номера нужен режим загрузчика.\n\
    1. Отключите питание колонки, оставив USB-кабель подключённым.\n\
    2. Зажмите Recovery и снова подключите питание.\n\
    3. Через несколько секунд отпустите кнопку. Подключение продолжится автоматически.";

/// A leftover usbplug, a direct MaskROM entry or an unreadable 330d
/// descriptor cannot identify the speaker. Keep one cancellable wait
/// across disconnects and mode changes. The generic download monitor
/// would immediately accept the same unidentified 330e again.
fn identify_loader(
    bus: &mut impl Bus,
    config: &Config,
    model: Model,
    timeout: Option<Duration>,
    progress: ProgressFn,
) -> Result<String, BringUpError> {
    use rockusb::DeviceMode::{Loader, MaskRom, UsbPlug};

    let hint = config.connect_text(model);
    let reentry_hint = if model == Model::Capsula {
        LOADER_HINT
    } else {
        hint
    };
    let start = Instant::now();
    let mut reentry: Option<DeviceWait> = None;
    loop {
        if let Some(wait) = &reentry {
            wait.check().map_err(wait_error)?;
            if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                return Err(BringUpError::UnknownIdentity);
            }
        }
        match bus.poll()? {
            Some(Loader) => {
                let serial = normalize_serial(bus.loader_serial());
                if is_identifying(&serial) {
                    if let Some(wait) = reentry {
                        wait.finish(progress).map_err(wait_error)?;
                    }
                    return Ok(serial);
                }
            }
            Some(MaskRom | UsbPlug) => {}
            mode if reentry.is_none() => {
                if let Some(other) = mode {
                    log::info!("режим {}, жду download-режим", other.label());
                }
                let remaining = timeout.map(|limit| limit.saturating_sub(start.elapsed()));
                wait_for_download(bus, remaining, hint, progress)?;
                continue;
            }
            _ => {}
        }
        reentry.get_or_insert_with(|| DeviceWait::begin(reentry_hint, progress));
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Bring the board into a working session. Only the stock loader
/// identifies a speaker. Keep its serial across every later mode change.
///
/// - Loader (330d) with a first-generation serial: [`Goal::StockLoader`]
///   keeps the stock loader — `firstgen = true`; [`Goal::UsbPlug`]
///   returns [`BringUpError::FirstGeneration`] without touching the
///   board (its locked BootROM rejects our loader anyway);
/// - Loader (330d) with a regular serial: [`Goal::StockLoader`] keeps
///   the stock loader; [`Goal::UsbPlug`] resets into MaskROM and loads
///   our loader — if it does not start (an incompatible-batch BootROM),
///   [`BringUpError::FirstGeneration`] names the column for the caller
///   to settle with the user;
/// - Other USB modes or no usable serial: wait for an identifying loader.
pub fn bring_up<B: Bus>(
    bus: &mut B,
    config: &Config,
    loader: &LoaderContainer,
    wait: Option<Duration>,
    goal: Goal,
    progress: ProgressFn,
) -> Result<BroughtUp<B::T>, BringUpError> {
    let model = match goal {
        Goal::StockLoader(model) => model,
        Goal::UsbPlug => Model::Capsula,
    };
    let serial = identify_loader(bus, config, model, wait, progress)?;
    let firstgen = model == Model::Capsula && is_first_generation(&serial);
    // Under Goal::UsbPlug the first generation is the
    // caller's decision, not ours: its locked BootROM
    // rejects our loader, so ask (the caller shows the
    // notice) instead of silently degrading. The board is
    // NOT reset — it stays on the loader persona.
    if firstgen && goal == Goal::UsbPlug {
        return Err(BringUpError::FirstGeneration { serial });
    }
    // Both stay on the stock loader: first generation
    // cannot run our usbplug at all, and a stock-loader
    // goal never reads above the stock read mask.
    if let Goal::StockLoader(model) = goal {
        let firstgen = firstgen || (model == Model::Capsula && is_batch_0100(&serial));
        let why = if model == Model::PrestigioSmartvoice {
            model.label()
        } else if firstgen {
            "первое поколение"
        } else {
            "без полного бэкапа"
        };
        let session = attach_stock_loader(bus, progress, why)?;
        return Ok(BroughtUp {
            session,
            serial,
            firstgen,
        });
    }
    // The board reached MaskROM, so the pipe is fine: a
    // loader that does not start there is an incompatible
    // BootROM (some 0100 batches) — the same first-
    // generation settlement, the column named for the
    // caller.
    let session = load_usbplug(bus, config, loader, progress)
        .map_err(|e| first_generation_or(e, serial.clone()))?;
    Ok(BroughtUp {
        session,
        serial,
        firstgen: false,
    })
}

/// Re-attach a KNOWN column after a mid-operation failure (a Windows
/// driver rebind, a wedged endpoint). Unlike [`bring_up`], every
/// persona is acceptable — the identity was read once already: the
/// loader persona re-reads the serial and refuses a different column,
/// a sighted usbplug is opened directly (its persona carries no
/// serial). First generation re-attaches the stock loader; a regular
/// column ends on a verified usbplug session ([`Goal::UsbPlug`]).
pub fn reattach<B: Bus>(
    bus: &mut B,
    config: &Config,
    loader: &LoaderContainer,
    serial: &str,
    firstgen: bool,
    progress: ProgressFn,
) -> Result<LoaderSession<B::T>, BringUpError> {
    let hint = config.connect_text(Model::Capsula);
    loop {
        let mode = bus.poll()?;
        let Some(mode) = mode else {
            wait_for_download(bus, None, hint, progress)?;
            continue;
        };
        match mode {
            rockusb::DeviceMode::Loader => {
                let seen = normalize_serial(bus.loader_serial());
                if seen != serial {
                    return Err(UsbError::WrongMode(format!(
                        "на шине другая колонка (S/N {seen}), жду S/N {serial}"
                    ))
                    .into());
                }
                if firstgen {
                    return attach_stock_loader(bus, progress, "первое поколение")
                        .map_err(BringUpError::Usb);
                }
                return load_usbplug(bus, config, loader, progress);
            }
            rockusb::DeviceMode::MaskRom => return download_usbplug(bus, config, loader, progress),
            // our own leftover usbplug from the interrupted attempt —
            // the identity is known, open it
            rockusb::DeviceMode::UsbPlug => {
                let mut s = bus.open_loader(rockusb::DeviceMode::UsbPlug)?;
                verify_usbplug_signatures(&mut s, config, progress)?;
                return Ok(s);
            }
            other => {
                log::info!("режим {}, жду download-режим", other.label());
                wait_for_download(bus, None, hint, progress)?;
                continue;
            }
        }
    }
}

/// From a live loader persona (330d): sanity-check the pipe, reset into
/// MaskROM, download our loader and open the verified usbplug session.
/// A wedged loader endpoint fails every transfer and can only be fixed
/// by re-entering the loader mode.
fn load_usbplug<B: Bus>(
    bus: &mut B,
    config: &Config,
    loader: &LoaderContainer,
    progress: ProgressFn,
) -> Result<LoaderSession<B::T>, BringUpError> {
    progress(Progress::Step(
        "штатный загрузчик: перезапускаю колонку в MaskROM".into(),
    ));
    let mut s = bus.open_loader(rockusb::DeviceMode::Loader)?;
    if let Err(e) = s.ready() {
        return Err(UsbError::WrongMode(format!(
            "штатный загрузчик не отвечает ({e}): передёрните \
             питание и войдите в режим лоадера заново"
        ))
        .into());
    }
    if let Err(e) = s.reset(RESET_SUBCODE_MASKROM) {
        return Err(UsbError::WrongMode(format!(
            "сброс в MaskROM отклонён ({e}): передёрните \
             питание и войдите в режим лоадера заново"
        ))
        .into());
    }
    bus.wait_mode(rockusb::DeviceMode::MaskRom, Duration::from_secs(15))?;
    download_usbplug(bus, config, loader, progress)
}

/// How long the downloaded loader has to come up as the usbplug
/// persona. On compatible hardware it enumerates within a couple of
/// seconds; the locked first-generation BootROM silently drops the
/// loader and the persona never appears — the maskrom entry itself
/// proves the pipe is fine, so this deadline separates "incompatible
/// BootROM" from a cable problem.
const USBPLUG_WAIT: Duration = Duration::from_secs(10);

/// A `bring_up` loader-start failure becomes [`BringUpError::
/// FirstGeneration`] naming the column; anything else (a dead 330d
/// session, a wrong mode) stays as-is for the caller to report.
fn first_generation_or(e: BringUpError, serial: String) -> BringUpError {
    match e {
        BringUpError::LoaderRejected => BringUpError::FirstGeneration { serial },
        other => other,
    }
}

/// The board is in MaskROM: download our loader into RAM (flash
/// untouched), wait for the usbplug persona and open a verified
/// session. A download rejected over the wire (a USB transfer reset —
/// the locked BootROM throws the loader out) is the same "did not
/// start" as the persona never appearing.
fn download_usbplug<B: Bus>(
    bus: &mut B,
    config: &Config,
    loader: &LoaderContainer,
    progress: ProgressFn,
) -> Result<LoaderSession<B::T>, BringUpError> {
    progress(Progress::Step(
        "MaskROM: загружаю служебный загрузчик в память (флеш не трогаю)".into(),
    ));
    {
        let mut m = MaskRomSession::new(bus.open_maskrom()?);
        m.download(loader).map_err(|error| {
            log::warn!("не удалось передать загрузчик Capsula JB в MaskROM: {error}");
            progress(Progress::Step(
                "не удалось передать служебный загрузчик".into(),
            ));
            BringUpError::LoaderRejected
        })?;
    }
    progress(Progress::Step("жду служебный загрузчик (до 10 с)".into()));
    if bus
        .wait_mode(rockusb::DeviceMode::UsbPlug, USBPLUG_WAIT)
        .is_err()
    {
        progress(Progress::Step("служебный загрузчик не запустился".into()));
        return Err(BringUpError::LoaderRejected);
    }
    let mut s = bus.open_loader(rockusb::DeviceMode::UsbPlug)?;
    verify_usbplug_signatures(&mut s, config, progress)?;
    Ok(s)
}

/// Open and sanity-check the stock rockusb loader (330d) and keep it as
/// the session. `why` names the reason for the degraded flow.
fn attach_stock_loader<B: Bus>(
    bus: &mut B,
    progress: ProgressFn,
    why: &str,
) -> rockusb::Result<LoaderSession<B::T>> {
    progress(Progress::Step(format!(
        "{why}: работаю через штатный загрузчик колонки"
    )));
    let mut s = bus.open_loader(rockusb::DeviceMode::Loader)?;
    if let Err(e) = s.ready() {
        return Err(UsbError::WrongMode(format!(
            "штатный загрузчик не отвечает ({e}): передёрните питание \
             и войдите в режим лоадера заново"
        )));
    }
    Ok(s)
}

/// Verify the usbplug signatures in DRAM: proof that our loader build is
/// running, whose RAM-patch address is known.
fn verify_usbplug_signatures<T: Transport>(
    s: &mut LoaderSession<T>,
    config: &Config,
    progress: ProgressFn,
) -> rockusb::Result<()> {
    let sig1 = hex::decode(&config.usbplug.signature1_hex)
        .map_err(|_| UsbError::Loader("signature1_hex is not hex".into()))?;
    let sig2 = hex::decode(&config.usbplug.signature2_hex)
        .map_err(|_| UsbError::Loader("signature2_hex is not hex".into()))?;
    let mut buf = [0u8; 64];
    for (addr, want, which) in [
        (config.usbplug.signature1_addr, &sig1, "signature1"),
        (config.usbplug.signature2_addr, &sig2, "signature2"),
    ] {
        s.read_mem(addr, &mut buf[..want.len()])?;
        if &buf[..want.len()] != want.as_slice() {
            progress(Progress::Step(format!(
                "проверка загрузчика не сошлась: {which} по адресу {addr:#x}"
            )));
            return Err(UsbError::WrongMode(
                "проверка загрузчика не сошлась (чужой загрузчик?)".into(),
            ));
        }
    }
    progress(Progress::Step("служебный загрузчик проверен".into()));
    Ok(())
}

/// Read and parse the on-device GPT (LBA1 + 33 sectors of entries).
/// Returns the parsed table together with the raw sectors (the backup
/// stores them as .gpt.bin).
pub fn read_gpt<T: Transport>(
    s: &mut LoaderSession<T>,
    progress: ProgressFn,
) -> rockusb::Result<(crate::gpt::Gpt, Vec<u8>)> {
    progress(Progress::Step("читаю таблицу разделов".into()));
    let mut buf = vec![0u8; 34 * 512];
    s.read_lba(1, &mut buf)?;
    let gpt = crate::gpt::Gpt::parse(&buf).map_err(|e| UsbError::Loader(format!("GPT: {e}")))?;
    Ok((gpt, buf))
}
