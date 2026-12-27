//! The GUI log bridge: domain crates keep logging through the `log`
//! facade (the repo rule — no println), and here the records are
//! formatted CLI-style (`HH:MM:SS.mmm LEVEL  message`, UTC) and
//! shipped into the UI's log pane over a channel. After teardown the
//! sink is detached and records fall back to stderr, so a late
//! `log::error!` from the caller is not lost.

use std::io::Write;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

static SINK: Mutex<Option<Sender<String>>> = Mutex::new(None);
static FILTER: OnceLock<Filter> = OnceLock::new();

/// Session events reported by the front end, distinct from UI diagnostics.
pub const SESSION: &str = "jb_gui::session";

fn in_journal(target: &str, level: log::Level) -> bool {
    let source = target.split("::").next().unwrap_or_default();
    if target == SESSION || matches!(source, "jb_core" | "jb_rockchip" | "jb_amlogic" | "win_drv") {
        level <= log::Level::Info
    } else {
        // Keep transport failures, skip USB enumeration and packet chatter.
        matches!(source, "rockusb" | "amlogic" | "nusb") && level <= log::Level::Warn
    }
}

/// Install the bridge globally (replaces whatever logger was there;
/// repeated installs only re-attach the sink — the global logger
/// itself can be set once per process).
pub fn install(tx: Sender<String>) {
    install_with_filter(tx, Filter::from_env());
}

#[cfg(test)]
pub fn install_for_test(tx: Sender<String>) {
    install_with_filter(tx, Filter::parse("off,jb_gui=info"));
}

fn install_with_filter(tx: Sender<String>, filter: Filter) {
    let _ = FILTER.set(filter);
    *SINK.lock().unwrap() = Some(tx);
    let _ = log::set_boxed_logger(Box::new(GuiLog));
    log::set_max_level(log::LevelFilter::Trace);
}

/// Detach the channel: subsequent records go to stderr (the UI is gone
/// by then — a returned error, a panic path).
pub fn detach() {
    *SINK.lock().unwrap() = None;
}

struct GuiLog;

impl log::Log for GuiLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        FILTER.get().is_none_or(|f| f.enabled(metadata))
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let sink = SINK.lock().unwrap().clone();
        if sink.is_some() && !in_journal(record.target(), record.level()) {
            return;
        }
        let line = format!("{} {:<5} {}", ts_ms(), record.level(), record.args());
        // Keep stderr available for the caller even if the window failed to open.
        let line = match sink {
            Some(tx) => match tx.send(line) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => line,
        };
        let _ = writeln!(std::io::stderr(), "{line}");
    }

    fn flush(&self) {}
}

/// A minimal RUST_LOG filter: a default level plus `module=level`
/// overrides matched by the longest module-path prefix (the common
/// `RUST_LOG=info,jb_rockchip=debug` shape). Unparseable directives
/// fall back to the default level.
struct Filter {
    default: log::LevelFilter,
    modules: Vec<(String, log::LevelFilter)>,
}

impl Filter {
    fn from_env() -> Self {
        Self::parse(&std::env::var("RUST_LOG").unwrap_or_default())
    }

    fn parse(spec: &str) -> Self {
        let mut default = log::LevelFilter::Info;
        let mut modules = Vec::new();
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match part.split_once('=') {
                None => {
                    if let Some(level) = parse_level(part) {
                        default = level;
                    }
                }
                Some((module, level)) => {
                    if let Some(level) = parse_level(level) {
                        modules.push((module.trim().to_string(), level));
                    }
                }
            }
        }
        Filter { default, modules }
    }

    fn enabled(&self, metadata: &log::Metadata) -> bool {
        let target = metadata.target();
        let mut best: Option<(usize, log::LevelFilter)> = None;
        for (module, level) in &self.modules {
            if target == module || target.starts_with(&format!("{module}::")) {
                let len = module.len();
                if best.is_none_or(|(l, _)| len > l) {
                    best = Some((len, *level));
                }
            }
        }
        let allowed = best.map(|(_, l)| l).unwrap_or(self.default);
        metadata.level() <= allowed
    }
}

fn parse_level(s: &str) -> Option<log::LevelFilter> {
    s.trim().to_ascii_lowercase().parse().ok()
}

/// `HH:MM:SS.mmm` UTC of now (the CLI logger's format).
fn ts_ms() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_keeps_session_events_and_transport_failures_only() {
        use log::Level::*;

        assert!(in_journal(SESSION, Info));
        assert!(in_journal("jb_core::session", Error));
        assert!(in_journal("jb_rockchip::platform", Info));
        assert!(in_journal("jb_amlogic::write", Warn));
        assert!(in_journal("win_drv", Info));
        assert!(in_journal("rockusb::monitor", Warn));
        assert!(in_journal("amlogic::nand", Error));
        assert!(!in_journal("rockusb::monitor", Info));
        assert!(!in_journal("jb_rockchip::session", Debug));
        for target in [
            "jb_gui::ui",
            "iced_winit",
            "winit",
            "cosmic_text",
            "jb_core_extra",
        ] {
            assert!(!in_journal(target, Info));
            assert!(!in_journal(target, Warn));
        }
    }

    fn is_on(f: &Filter, target: &str, level: log::Level) -> bool {
        let rec = log::Record::builder()
            .level(level)
            .target(target)
            .args(format_args!(""))
            .build();
        f.enabled(rec.metadata())
    }

    #[test]
    fn filter_matches_global_and_module_levels() {
        let f = Filter::parse("info,jb_rockchip=debug");
        assert!(is_on(&f, "jb_rockchip", log::Level::Debug));
        assert!(is_on(&f, "jb_rockchip::session", log::Level::Debug));
        assert!(!is_on(&f, "jb_rockchip", log::Level::Trace));
        assert!(!is_on(&f, "jb_amlogic", log::Level::Debug));
        assert!(is_on(&f, "jb_amlogic", log::Level::Info));

        let f = Filter::parse("");
        assert_eq!(f.default, log::LevelFilter::Info);
        assert!(is_on(&f, "anything", log::Level::Warn));
        assert!(!is_on(&f, "anything", log::Level::Debug));
    }
}
