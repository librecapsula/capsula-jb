//! capsula-jb — the VK Capsula userspace jailbreak CLI: backup /
//! userdata-overlay / monitor. The data partition is not signed and is
//! freely rewritable. A stock OTA can precede the overlay write.

mod backend;
mod logging;
mod progress;

use anyhow::{Context, bail};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{CommandFactory, Parser, Subcommand};

use jb_core::backup_catalog::{self, BackupEntry};
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::ota::Package;
use jb_core::overlay::WifiNetwork;
use jb_core::progress::UserCancelled;
use jb_core::scenario::{BackupState, Params, WriteKind, WritePlan};
use jb_core::session::{Command as SessionCommand, Decision, Event, Session};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

/// The `--model` / `backup-delete <model>` value parser over the model
/// registry: clap validates and lists the possible values itself.
fn model_parser() -> impl TypedValueParser<Value = Model> {
    PossibleValuesParser::new(Model::ALL.iter().map(|m| m.name()))
        .map(|name: String| Model::from_name(&name).expect("possible value"))
}

#[derive(Parser)]
#[command(
    name = "capsula-jb",
    version,
    about = "Джейлбрейк VK Capsula и диагностика Prestigio SmartVoice",
    after_help = "Диагностика Prestigio SmartVoice без записи\n  capsula-jb --cli --model prestigio-smartvoice inspect\n\nОбычная прошивка с бэкапом для отката\n  capsula-jb --cli --model capsula\n  capsula-jb --cli --model capsula-mini-amlogic\n\nОткат из бэкапа этой колонки\n  capsula-jb --cli --model capsula restore\n  capsula-jb --cli --model capsula-mini-amlogic restore\n\nЕсли снятие бэкапа прервалось, повторите команду. Новый бэкап будет снят с начала."
)]
struct Cli {
    /// Запустить без окна и паузы при выходе
    #[arg(long, global = true)]
    cli: bool,

    /// Открыть графический интерфейс (по умолчанию без аргументов)
    #[cfg(feature = "gui")]
    #[arg(long, exclusive = true)]
    gui: bool,

    /// Модель подключаемой колонки
    #[arg(long, value_name = "MODEL", global = true, value_parser = model_parser())]
    model: Option<Model>,

    /// Время ожидания подключения до начала записи, в секундах (0 — без ограничения)
    #[arg(long, value_name = "SEC", default_value = "0", global = true)]
    wait: u64,

    /// Подтвердить запись со всеми обновлениями или удаление выбранной копии
    #[arg(long, global = true)]
    yes: bool,

    /// Сохранить сводку и полный журнал сеанса для GitHub в новый файл
    #[arg(long, value_name = "FILE", global = true)]
    report: Option<PathBuf>,

    /// Удалить текущие данные колонки и создать чистый раздел
    #[arg(long, help_heading = "Только для прошивки")]
    format_userdata: bool,

    /// Пропустить проверку и создание бэкапа. Сам флаг не удаляет данные
    #[arg(long, help_heading = "Только для прошивки")]
    no_backup: bool,

    /// Не устанавливать ADB и не проверять запуск по USB
    #[arg(long, help_heading = "Только для прошивки")]
    no_adbd: bool,

    /// Отключить автозапуск голосового помощника и самопроверку после обновления
    #[arg(long, help_heading = "Только для прошивки")]
    disable_voice_agent: bool,

    /// Настроить Wi-Fi WPA/WPA2-Personal, пароль из CAPSULA_WIFI_PASSWORD
    #[arg(long, value_name = "SSID", help_heading = "Только для прошивки")]
    wifi_ssid: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Показать проверенные пакеты по платформам без подключения колонки
    Firmwares,
    /// Проверить локальный пакет Rockchip по размеру, SHA256, RKFW и devinfo без USB
    VerifyRkfw {
        /// Точный идентификатор из списка firmwares
        platform: String,
        file: PathBuf,
    },
    /// Прочитать сведения о Prestigio SmartVoice через штатный Loader без записи
    Inspect,
    /// Создать полный бэкап или проверить существующий
    Backup,
    /// Восстановить колонку из её бэкапа. На Мини с неизвестной системой вернуть разметку и оба слота
    Restore,
    /// Вернуть штатную прошивку из OTA на Мини с неопознанной системой. Данные будут удалены
    RestoreStock,
    /// Показать бэкапы и незавершённые попытки на компьютере
    Backups {
        /// Проверить опубликованные бэкапы, включая SHA256 всех файлов
        #[arg(long)]
        verify: bool,
    },
    /// Удалить указанную копию без подключения колонки
    #[command(name = "backup-delete")]
    BackupDelete {
        /// Модель колонки, с которой снят бэкап
        #[arg(id = "backup_model", value_name = "MODEL", value_parser = model_parser())]
        model: Model,
        /// Серийный номер колонки
        serial: String,
    },
    /// Показать подключения и отключения USB
    Monitor,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let argc = std::env::args_os().len();
    // A desktop launch may have no terminal at all. Never initialize
    // the window system for CLI commands, including redirected runs.
    #[cfg(feature = "gui")]
    if cli.gui || argc == 1 {
        // clap's exclusive only covers other arguments, not subcommands.
        if cli.command.is_some() {
            Cli::command()
                .error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "--gui нельзя совмещать с подкомандами",
                )
                .exit();
        }
        let _ = win_drv::fix_cwd_if_system32();
        #[cfg(windows)]
        win_drv::detach_own_console();
        #[cfg(target_os = "macos")]
        fix_finder_cwd()?;
        if let Err(e) = jb_gui::run(backend::for_model) {
            log::error!("{e:?}");
            std::process::exit(1);
        }
        return Ok(());
    }

    // Give agents a discovery command that needs neither a model nor USB.
    if argc == 1 || (cli.cli && argc == 2) {
        return Ok(Cli::command().print_help()?);
    }
    let pause = !cli.cli;
    // The logger comes first: all output, including the final error,
    // goes through it.
    let log = logging::init(cli.report.is_some());
    if let Some(cwd) = win_drv::fix_cwd_if_system32() {
        log::info!("рабочий каталог: {}", cwd.display());
    }
    let wait = if cli.wait == 0 {
        None
    } else {
        Some(Duration::from_secs(cli.wait))
    };
    // The scenario lives in an inner function: neither `?` nor `bail!`
    // inside it lets an error slip past the interception below
    // (otherwise the runtime prints «Error: …» without a timestamp).
    let mut export = None;
    let result = run(cli, wait, &mut export);
    if let Err(e) = &result {
        if e.is::<UserCancelled>() {
            log::info!("{e:#}");
        } else {
            log::error!("{e:?}");
        }
    }
    // Include the final error or cancellation, but not the export's own path.
    if let Some(export) = export {
        export.finish(log.try_iter());
    }
    // Launched from a normal console, Windows elevates the tool into a
    // NEW console window (see the UAC manifest note in .cargo/config.toml);
    // keep that window open so the output is readable. A shared terminal
    // or a redirected/none console gets no pause.
    if pause {
        win_drv::pause_if_own_console();
    }
    match result {
        Ok(()) => Ok(()),
        // The error is already logged with a timestamp; exit silently
        // with code 1 so the runtime does not print it a second time
        // («Error: …»).
        Err(_) => std::process::exit(1),
    }
}

/// Finder launches an app with / as the working directory. Keep backup/
/// and work/ next to the bundle, just like running from the archive folder.
#[cfg(all(feature = "gui", target_os = "macos"))]
fn fix_finder_cwd() -> std::io::Result<()> {
    use std::path::Path;
    if std::env::current_dir()? == Path::new("/") {
        let exe = std::env::current_exe()?;
        if let Some(app) = exe.ancestors().nth(3)
            && app.extension().is_some_and(|ext| ext == "app")
            && let Some(dir) = app.parent()
        {
            std::env::set_current_dir(dir)?;
        }
    }
    Ok(())
}

impl Cli {
    fn validate(&self) -> anyhow::Result<()> {
        if self.report.is_some()
            && matches!(
                self.command,
                Some(
                    Command::Monitor
                        | Command::Backups { .. }
                        | Command::BackupDelete { .. }
                        | Command::Firmwares
                        | Command::VerifyRkfw { .. }
                )
            )
        {
            bail!("--report доступен для операций с колонкой");
        }
        let diagnostics = self.model.is_some_and(Model::diagnostics_only);
        if matches!(self.command, Some(Command::Inspect)) && !diagnostics {
            bail!("inspect требует --model prestigio-smartvoice");
        }
        if diagnostics
            && matches!(
                self.command,
                Some(Command::Backup | Command::Restore | Command::RestoreStock)
            )
        {
            bail!("Для Prestigio SmartVoice доступна только диагностика (inspect).");
        }
        if self.command.is_some() || diagnostics {
            for (enabled, flag) in [
                (self.format_userdata, "--format-userdata"),
                (self.no_backup, "--no-backup"),
                (self.no_adbd, "--no-adbd"),
                (self.disable_voice_agent, "--disable-voice-agent"),
                (self.wifi_ssid.is_some(), "--wifi-ssid"),
            ] {
                if enabled {
                    bail!("{flag} доступен только при прошивке");
                }
            }
        }
        if let Some(Command::BackupDelete { model, .. }) = &self.command
            && self.model.is_some_and(|selected| selected != *model)
        {
            bail!("модель в --model не совпадает с моделью удаляемого бэкапа");
        }
        Ok(())
    }
}

/// Parse the subcommand and run the scenario; all errors go through
/// the return value (intercepted in main and logged with a timestamp).
/// The scenario runs on the session worker thread; this loop is the
/// UI side: progress bars, confirmations, the final result.
fn run(cli: Cli, wait: Option<Duration>, export: &mut Option<ReportFile>) -> anyhow::Result<()> {
    cli.validate()?;
    let command = match cli.command {
        Some(Command::Firmwares) => {
            for package in Package::ALL {
                if cli.model.is_none_or(|model| model == package.model()) {
                    println!("{}\t{}", package.platform(), package.version());
                }
            }
            return Ok(());
        }
        Some(Command::VerifyRkfw { platform, file }) => {
            let package = Package::ALL
                .iter()
                .find(|p| p.platform() == platform && cli.model.is_none_or(|m| m == p.model()))
                .with_context(|| {
                    format!("Нет проверенного пакета для платформы {platform} и выбранной модели")
                })?;
            let input = std::fs::File::open(&file).with_context(|| file.display().to_string())?;
            let loader = jb_rockchip::verify_rkfw(*package, input, &|_| {})?;
            log::info!(target: logging::PROMPT,
                "Пакет проверен · {} · {}\nSHA-256 загрузчика в RKFW и RKAF  {loader}",
                package.platform(),
                package.version()
            );
            return Ok(());
        }
        Some(Command::Inspect) => SessionCommand::InspectDevice,
        None if cli.model.is_some_and(Model::diagnostics_only) => SessionCommand::InspectDevice,
        Some(Command::Monitor) => return monitor_bus(),
        Some(Command::Backups { verify }) => return list_backups(Path::new("backup"), verify),
        Some(Command::BackupDelete { model, serial }) => {
            return delete_backup(model, &serial, cli.yes);
        }
        None => SessionCommand::Jailbreak(Params {
            format_userdata: cli.format_userdata,
            no_backup: cli.no_backup,
            adbd: !cli.no_adbd,
            disable_voice_agent: cli.disable_voice_agent,
            wifi: match cli.wifi_ssid {
                Some(ssid) => {
                    let password = std::env::var("CAPSULA_WIFI_PASSWORD")
                        .map_err(|_| anyhow::anyhow!("укажите пароль в CAPSULA_WIFI_PASSWORD"))?;
                    Some(WifiNetwork::new(&ssid, &password)?)
                }
                None => None,
            },
        }),
        Some(Command::Backup) => SessionCommand::Backup,
        Some(Command::RestoreStock) => {
            if cli.model != Some(Model::CapsulaMiniAmlogic) {
                bail!("restore-stock требует --model capsula-mini-amlogic");
            }
            SessionCommand::RestoreStock
        }
        Some(Command::Restore) => SessionCommand::Restore,
    };
    let Some(model) = cli.model else {
        bail!("укажите модель: --model {}", Model::names());
    };
    // Reserve a new file before USB work. An export error after a completed
    // write must not suggest repeating the operation.
    *export = cli
        .report
        .as_deref()
        .map(|path| ReportFile::create(path, model, &command))
        .transpose()?;
    let session = Session::spawn(backend::for_model(model), wait);
    let restricted_error = restricted_loader_error(&command);
    session.command(command);
    handle_events(session.events(), cli.yes, restricted_error, export.as_mut())
}

struct ReportFile {
    path: PathBuf,
    file: std::fs::File,
    model: Model,
    report: jb_core::report::Report,
}

impl ReportFile {
    fn create(path: &Path, model: Model, command: &SessionCommand) -> anyhow::Result<Self> {
        let file = std::fs::File::create_new(path)
            .with_context(|| format!("не удалось создать новый файл отчёта {}", path.display()))?;
        let mut report = jb_core::report::Report::default();
        report.begin(command);
        Ok(Self {
            path: path.to_owned(),
            file,
            model,
            report,
        })
    }

    fn finish(mut self, lines: impl Iterator<Item = String>) {
        use std::io::Write;
        let log = lines.collect::<Vec<_>>().join("\n");
        let text = self.report.text_with_log(self.model, "CLI", &log);
        match writeln!(self.file, "{text}") {
            Ok(()) => {
                log::info!(target: logging::PROMPT, "Отчёт для GitHub сохранён в {}. Перед публикацией проверьте журнал на наличие личных данных.", self.path.display())
            }
            Err(error) => {
                log::error!(target: logging::PROMPT, "Не удалось сохранить отчёт. {error}")
            }
        }
    }
}

fn handle_events(
    events: impl IntoIterator<Item = Event>,
    yes: bool,
    restricted_error: Option<&str>,
    mut export: Option<&mut ReportFile>,
) -> anyhow::Result<()> {
    let p = progress::CliProgress::new();
    // Keep the actionable prompt error (e.g. non-interactive stdin) while
    // the worker finishes handling our refusal.
    let mut abort_reason = None;
    let mut answer = |reply: Sender<Decision>, result: anyhow::Result<()>| {
        let decision = match result {
            Ok(()) => Decision::Proceed,
            Err(error) => {
                abort_reason = Some(error);
                Decision::Abort
            }
        };
        let _ = reply.send(decision);
    };
    for event in events {
        if let Some(output) = &mut export {
            output.report.record(&event);
        }
        match event {
            Event::WaitingForDevice { hints } => {
                for h in hints {
                    log::info!("{h}");
                }
            }
            Event::Connecting => {
                log::info!("устройство найдено — подготавливаю колонку…")
            }
            // The session logs the model and serial number for both UIs.
            Event::DeviceConnected { .. } => {}
            // The platform logs the backup details inside
            // ensure_backup; nothing to add here.
            Event::BackupState(_) | Event::RecoveryBackupReady { .. } => {}
            Event::Progress(ev) => p.handle(ev),
            Event::ConfirmRequested { plan, reply } => answer(reply, confirm_write(&plan, yes)),
            Event::AttentionRequested { notice, reply } => {
                for line in notice {
                    log::warn!(target: logging::PROMPT, "{line}");
                }
                if let Some(reason) = restricted_error {
                    answer(reply, Err(anyhow::anyhow!("{reason}")));
                } else {
                    answer(reply, Ok(()));
                }
            }
            Event::ConnectFailed { why, reply } => {
                let retry = if yes {
                    Err(anyhow::anyhow!("Подключение не удалось. {why}"))
                } else {
                    ask_yes(
                        &format!("{why}\nПовторить поиск колонки?"),
                        "Проверьте подключение и повторите команду.",
                    )
                };
                answer(reply, retry)
            }
            Event::Finished(result) => {
                if let Err(err) = &result
                    && !err.is::<jb_core::session::WriteInterrupted>()
                    && err.is::<jb_core::firmware::RecoveryAvailable>()
                {
                    log::warn!(
                        "С полным бэкапом этой колонки запустите capsula-jb --cli --model capsula-mini-amlogic restore. \
                         Для чистой системы из OTA с удалением данных запустите capsula-jb --cli --model capsula-mini-amlogic restore-stock"
                    );
                }
                return result
                    .map(|_| ())
                    .map_err(|err| abort_reason.unwrap_or(err));
            }
        }
    }
    bail!("поток сессии завершился неожиданно")
}

/// A question and the plan it covers must remain visible even with RUST_LOG=error.
fn confirm_write(plan: &WritePlan, yes: bool) -> anyhow::Result<()> {
    if let Some(update) = &plan.update {
        log::warn!(target: logging::PROMPT,
            "{} Затем без перезагрузки будет записан образ данных.",
            update.description()
        );
    }
    log::info!(target: logging::PROMPT,
        "{} · {}\n{}",
        plan.partition,
        humansize(plan.size),
        plan.mode
    );
    if yes {
        return Ok(());
    }
    let question = match plan.kind {
        WriteKind::RestoreStock => "Стереть данные без бэкапа и восстановить оба слота из OTA?",
        WriteKind::RecoverBackup => "Заменить оба слота и данные содержимым бэкапа?",
        WriteKind::RestoreBackup => "Восстановить из бэкапа?",
        WriteKind::Jailbreak
            if plan
                .update
                .as_ref()
                .is_some_and(|update| update.is_firstgen()) =>
        {
            "Установить штатную прошивку в оба слота и стереть данные без бэкапа?"
        }
        WriteKind::Jailbreak if plan.update.is_some() => {
            "Сменить версию прошивки и записать данные?"
        }
        WriteKind::Jailbreak => "Записать образ на колонку?",
    };
    ask_yes(
        question,
        "Запись не началась. После согласования всего плана повторите с --yes.",
    )
}

/// Do not suggest erasing data to a user who only asked for a backup or restore.
fn restricted_loader_error(command: &SessionCommand) -> Option<&'static str> {
    match command {
        SessionCommand::Jailbreak(params) if params.allows_restricted_flash() => None,
        SessionCommand::Jailbreak(_) => Some(
            "Ограниченный загрузчик Rockchip. Прошивка возможна только с \
             --no-backup --format-userdata и удалит все данные.",
        ),
        _ => Some("Ограниченный загрузчик Rockchip. Бэкап и восстановление недоступны."),
    }
}

fn ask_yes(question: &str, guidance: &str) -> anyhow::Result<()> {
    use std::io::{IsTerminal, Write};
    log::info!(target: logging::PROMPT, "{question} [y/N]");
    std::io::stdout().flush()?;
    if !std::io::stdin().is_terminal() {
        bail!("Нужно подтверждение. Ввод не интерактивен. {guidance}");
    }
    let mut ans = String::new();
    std::io::stdin().read_line(&mut ans)?;
    if !matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!(UserCancelled);
    }
    Ok(())
}

/// The ADB VID/PID alone is ambiguous. Show serials so different
/// Android devices can be distinguished in the log.
fn monitor_bus() -> anyhow::Result<()> {
    log::info!("Монитор USB (2207:* rockchip, 1b8e:c003 amlogic, 18d1:4e26 ADB), Ctrl-C — выход.");
    let mut m = rockusb::DeviceMonitor::new();
    let mut amlogic_on_bus = ::amlogic::present().unwrap_or(false);
    let mut adb = ::amlogic::monitor::adb_gadgets().unwrap_or_default();
    m.poll()?;
    if let Some(best) = rockusb::transport::DeviceMode::best(m.modes()) {
        log::info!("сейчас на шине: 2207:{:04x} ({})", best.pid(), best.label());
    }
    if amlogic_on_bus {
        log::info!("сейчас на шине: 1b8e:c003 (amlogic download)");
    }
    for (_, serial) in &adb {
        log::info!("сейчас на шине: 18d1:4e26 (ADB, {serial})");
    }
    loop {
        m.poll()?;
        let now = ::amlogic::present().unwrap_or(amlogic_on_bus);
        if now != amlogic_on_bus {
            if now {
                log::info!("появился 1b8e:c003 (amlogic download)");
            } else {
                log::info!("пропал   1b8e:c003 (amlogic download)");
            }
            amlogic_on_bus = now;
        }
        if let Ok(current) = ::amlogic::monitor::adb_gadgets() {
            for (_, serial) in current.iter().filter(|d| !adb.contains(d)) {
                log::info!("появился 18d1:4e26 (ADB, {serial})");
            }
            for (_, serial) in adb.iter().filter(|d| !current.contains(d)) {
                log::info!("пропал   18d1:4e26 (ADB, {serial})");
            }
            adb = current;
        }
        std::thread::sleep(rockusb::monitor::POLL_INTERVAL);
    }
}

#[derive(Default)]
struct BackupListing {
    published: Vec<BackupEntry>,
    incomplete: Vec<PathBuf>,
    invalid: Vec<(PathBuf, String)>,
}

/// Pick the backend from the directory, never from an unchecked manifest.
/// Only published backups have a capture date and can be verified.
fn scan_backups(root: &Path) -> anyhow::Result<BackupListing> {
    let mut listing = BackupListing::default();
    for &model in Model::ALL {
        let parent = root.join(model.name());
        let dirs = match std::fs::read_dir(&parent) {
            Ok(dirs) => dirs,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                listing.invalid.push((parent, error.to_string()));
                continue;
            }
        };
        let backend = backend::for_model(model);
        for dir in dirs {
            let dir = dir.with_context(|| format!("чтение каталога {}", parent.display()))?;
            let kind = dir
                .file_type()
                .with_context(|| format!("чтение {}", dir.path().display()))?;
            if kind.is_file() {
                continue;
            }
            let name = dir.file_name();
            let Some(serial) = name.to_str() else {
                listing
                    .invalid
                    .push((dir.path(), "некорректное имя каталога".into()));
                continue;
            };
            if serial.starts_with('.') || serial.starts_with("failed-") {
                continue;
            }
            if !kind.is_dir() || jb_core::backup_store::dir_name(serial) != serial {
                listing
                    .invalid
                    .push((dir.path(), "некорректный каталог бэкапа".into()));
                continue;
            }
            match backend.backup_state_at(&parent, serial) {
                BackupState::None => {}
                BackupState::Incomplete => listing.incomplete.push(dir.path()),
                BackupState::Invalid { dir, reason } => listing.invalid.push((dir, reason)),
                BackupState::Complete { dir } => {
                    match backup_catalog::read_for(&dir, model, serial) {
                        Ok(entry) => listing.published.push(entry),
                        Err(error) => listing.invalid.push((dir, format!("{error:#}"))),
                    }
                }
            }
        }
    }
    listing
        .published
        .sort_by(|a, b| a.manifest.created_utc.cmp(&b.manifest.created_utc));
    listing.incomplete.sort();
    listing.invalid.sort();
    Ok(listing)
}

fn list_backups(root: &Path, verify: bool) -> anyhow::Result<()> {
    let listing = scan_backups(root)?;
    if listing.published.is_empty() && listing.incomplete.is_empty() && listing.invalid.is_empty() {
        log::info!("бэкапов нет");
        return Ok(());
    }
    let mut failures = listing.invalid.len();
    for e in &listing.published {
        log::info!(
            "{} · серийный номер {} · {} · {}",
            e.manifest.model.label(),
            e.manifest.serial,
            e.manifest.created_utc,
            humansize(e.total_bytes()),
        );
        log::info!("  каталог: {}", e.dir.display());
        if verify {
            let backend = backend::for_model(e.manifest.model);
            match backend.verify_backup(e) {
                Ok(()) => {
                    log::info!("  файлы проверены");
                    if let Some(info) = jb_core::firmware::inspect(e, backend.firmware_reader()) {
                        log::info!("  {info}");
                    }
                }
                Err(err) => {
                    log::error!("{} · проверка не пройдена: {err:#}", e.dir.display());
                    failures += 1;
                }
            }
        }
    }
    for dir in listing.incomplete {
        log::warn!(
            "{} · бэкап не завершён, при повторе будет снят заново",
            dir.display()
        );
    }
    for (dir, reason) in listing.invalid {
        log::warn!("{} · ошибка бэкапа: {reason}", dir.display());
    }
    if verify && failures > 0 {
        bail!("ошибок при проверке бэкапов: {failures}");
    }
    Ok(())
}

/// `capsula-jb backup-delete <model> <serial>` — the offline twin of the
/// GUI's "delete backup" button. The confirmation follows the write
/// rules: interactive [y/N], non-interactive (agents) refuses and
/// points at --yes.
fn delete_backup(model: Model, serial: &str, yes: bool) -> anyhow::Result<()> {
    let dir = Path::new("backup")
        .join(model.name())
        .join(jb_core::backup_store::dir_name(serial));
    let entry = backup_catalog::read_for(&dir, model, serial)
        .with_context(|| format!("удаление невозможно, проверьте {}", dir.display()))?;
    if !yes {
        ask_yes(
            &format!(
                "Удалить бэкап {} · {} · {} · {}?",
                entry.dir.display(),
                model.label(),
                entry.manifest.created_utc,
                humansize(entry.total_bytes())
            ),
            "Копия сохранена. После согласования удаления повторите с --yes.",
        )?;
    }
    jb_core::backup_catalog::delete(&entry, model, serial)?;
    log::info!("удалён: {}", entry.dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jb_core::backup_store::CaptureDirectory;
    use std::fs;

    #[test]
    fn reject_flash_only_flags_and_contradictory_models_before_usb_or_deletion() {
        for args in [
            "backup --format-userdata",
            "restore --no-adbd",
            "restore-stock --no-backup",
            "--no-adbd backup",
            "--model capsula backup-delete capsula-mini-amlogic TEST --yes",
            "backups --report issue.txt",
            "--model prestigio-smartvoice --yes --format-userdata --no-backup",
            "--model prestigio-smartvoice restore",
            "--model prestigio-smartvoice backup",
            "--model capsula inspect",
        ] {
            if let Ok(cli) =
                Cli::try_parse_from(std::iter::once("capsula-jb").chain(args.split_whitespace()))
            {
                assert!(cli.validate().is_err(), "{args}");
            }
        }
        let Err(help) = Cli::try_parse_from(["capsula-jb", "restore", "--help"]) else {
            panic!("expected restore help");
        };
        assert!(help.to_string().contains("--model"));
        assert!(!help.to_string().contains("--format-userdata"));
        let cli =
            Cli::try_parse_from(["capsula-jb", "--model", "capsula", "--yes", "restore"]).unwrap();
        assert!(cli.validate().is_ok());
        assert!(
            Cli::try_parse_from(["capsula-jb", "--model", "capsula", "--allow-partial-backup"])
                .is_err()
        );
    }

    #[test]
    fn yes_cannot_authorize_a_restricted_flash_or_a_partial_backup() {
        let flash = |no_backup, format_userdata| {
            SessionCommand::Jailbreak(Params {
                no_backup,
                format_userdata,
                ..Params::default()
            })
        };
        for (command, allowed) in [
            (SessionCommand::Backup, false),
            (SessionCommand::Restore, false),
            (flash(false, false), false),
            (flash(true, false), false),
            (flash(false, true), false),
            (flash(true, true), true),
        ] {
            let (reply, answer) = std::sync::mpsc::channel();
            let events = [
                Event::AttentionRequested {
                    notice: vec![],
                    reply,
                },
                Event::Finished(Err(UserCancelled.into())),
            ];
            let result =
                handle_events(events, true, restricted_loader_error(&command), None).unwrap_err();
            if allowed {
                assert_eq!(answer.try_recv().unwrap(), Decision::Proceed);
                assert!(result.is::<UserCancelled>());
            } else {
                assert_eq!(answer.try_recv().unwrap(), Decision::Abort);
                assert_eq!(
                    result.to_string().contains("--no-backup --format-userdata"),
                    matches!(command, SessionCommand::Jailbreak(_))
                );
            }
        }
    }

    #[test]
    fn yes_does_not_retry_and_the_report_keeps_the_masked_error() -> anyhow::Result<()> {
        let tmp = CaptureDirectory::create(&std::env::temp_dir(), "capsula-report")?;
        let path = tmp.path().join("issue.txt");
        let create = || ReportFile::create(&path, Model::Capsula, &SessionCommand::Restore);
        let mut export = create()?;
        let (reply, answer) = std::sync::mpsc::channel();
        let events = [
            Event::Connecting,
            Event::ConnectFailed {
                why: "USB timeout, S/N 123456PRIVATE".into(),
                reply,
            },
            Event::Finished(Err(UserCancelled.into())),
        ];
        let error = handle_events(events, true, None, Some(&mut export)).unwrap_err();
        assert_eq!(answer.try_recv()?, Decision::Abort);
        assert!(error.to_string().contains("PRIVATE"));
        export.finish(
            [
                "01:02:03.456 INFO  Looking for USB".to_owned(),
                format!("01:02:04.567 ERROR {error}"),
            ]
            .into_iter(),
        );
        assert!(create().is_err());
        let report = fs::read_to_string(path)?;
        assert!(report.contains("CLI") && report.contains("Ошибка подключения"));
        assert!(report.contains("01:02:03.456 INFO  Looking for USB"));
        assert!(
            report.contains("01:02:04.567 ERROR Подключение не удалось. USB timeout, S/N 123456…")
        );
        assert!(!report.contains("PRIVATE"));
        fs::remove_dir_all(tmp.path())?;
        Ok(())
    }

    #[test]
    fn listing_separates_unfinished_and_damaged_backups() -> anyhow::Result<()> {
        let tmp = CaptureDirectory::create(&std::env::temp_dir(), "capsula-cli")?;
        let root = tmp.path();
        let mini = root.join(Model::CapsulaMiniAmlogic.name());
        let mut env = b"deviceid=ABCD1234\n".to_vec();
        env.resize(amlogic::ENV_SIZE, 0);
        jb_amlogic::capture::start_capture(&mini, &env)?;
        for name in ["failed-1", ".hidden"] {
            let dir = mini.join(name);
            fs::create_dir(&dir)?;
            fs::write(dir.join(backup_catalog::MANIFEST), b"{")?;
        }
        let listing = scan_backups(root)?;
        assert!(listing.published.is_empty() && listing.invalid.is_empty());
        assert_eq!(listing.incomplete, [mini.join("ABCD1234")]);
        list_backups(root, true)?;

        for model in Model::ALL {
            let dir = root.join(model.name()).join("DEADBEEF");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(backup_catalog::MANIFEST), b"{")?;
        }
        let listing = scan_backups(root)?;
        assert_eq!(listing.invalid.len(), Model::ALL.len());
        assert_eq!(listing.incomplete.len(), 1);
        list_backups(root, false)?;
        assert!(list_backups(root, true).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
