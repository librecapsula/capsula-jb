//! The unified CLI logger: all tool output goes through the `log`
//! crate — both scenario steps and messages from the domain crates
//! (rockusb, amlogic, jb-core). Line format is
//! `HH:MM:SS.mmm LEVEL  message` (UTC, milliseconds; the level is
//! mandatory — INFO/WARN/ERROR/DEBUG). Output to stdout: the whole log
//! in one stream, `> file` captures everything. The level comes from
//! RUST_LOG (info by default).

use crate::progress;
use jb_core::format::ts_ms;
use log::{Log, Metadata, Record};
use std::io::Write;

pub const PROMPT: &str = "jb_cli::prompt";

fn build(builder: &mut env_logger::Builder) -> env_logger::Logger {
    builder
        .format(|buf, record| writeln!(buf, "{} {:<5} {}", ts_ms(), record.level(), record.args()))
        .target(env_logger::Target::Stdout)
        .build()
}

/// Initialize the global logger; called once at the start of main,
/// before any output.
pub fn init() {
    let inner = build(&mut env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    ));
    // Filtering diagnostics must never hide a question or its consequences.
    let prompt = build(env_logger::Builder::new().filter_level(log::LevelFilter::Info));
    log::set_max_level(inner.filter().max(log::LevelFilter::Info));
    // A duplicate logger is impossible (set_boxed_logger is the very
    // first thing main does), so a failure here means a programming
    // error — silently continuing is wrong, but crashing the CLI over
    // it is not worth it either.
    let _ = log::set_boxed_logger(Box::new(BarAware { inner, prompt }));
}

/// A logger that yields the line to the active progress bar: warnings
/// from the domain crates arrive mid-transfer too, and without suspend
/// the bar rendering would overwrite them on the terminal.
struct BarAware {
    inner: env_logger::Logger,
    prompt: env_logger::Logger,
}

impl Log for BarAware {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.target() == PROMPT || self.inner.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let logger = if record.target() == PROMPT {
            &self.prompt
        } else {
            &self.inner
        };
        match progress::active_bar() {
            Some(bar) => bar.suspend(|| logger.log(record)),
            None => logger.log(record),
        }
    }

    fn flush(&self) {
        self.inner.flush();
        self.prompt.flush();
    }
}
