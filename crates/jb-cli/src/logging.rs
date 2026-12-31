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
use std::sync::mpsc::{self, Receiver, Sender};

pub const PROMPT: &str = "jb_cli::prompt";

fn build(builder: &mut env_logger::Builder, capture: Option<Sender<String>>) -> env_logger::Logger {
    builder
        .format(move |buf, record| {
            // Both the worker and CLI pass through here after filtering.
            // Format once so the report gets the exact terminal timestamps.
            let line = format!("{} {:<5} {}", ts_ms(), record.level(), record.args());
            writeln!(buf, "{line}")?;
            if let Some(tx) = &capture {
                let _ = tx.send(line);
            }
            Ok(())
        })
        .target(env_logger::Target::Stdout)
        .build()
}

/// Initialize the global logger; called once at the start of main,
/// before any output.
pub fn init(report: bool) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    let capture = report.then_some(tx);
    let inner = build(
        &mut env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")),
        capture.clone(),
    );
    // Filtering diagnostics must never hide a question or its consequences.
    let prompt = build(
        env_logger::Builder::new().filter_level(log::LevelFilter::Info),
        capture,
    );
    log::set_max_level(inner.filter().max(log::LevelFilter::Info));
    // A duplicate logger is impossible (set_boxed_logger is the very
    // first thing main does), so a failure here means a programming
    // error — silently continuing is wrong, but crashing the CLI over
    // it is not worth it either.
    let _ = log::set_boxed_logger(Box::new(BarAware { inner, prompt }));
    rx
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

#[test]
fn report_captures_visible_worker_records_and_prompts_in_order() {
    let (tx, rx) = mpsc::channel();
    let logger = BarAware {
        inner: build(
            env_logger::Builder::new()
                .is_test(true)
                .filter_level(log::LevelFilter::Error),
            Some(tx.clone()),
        ),
        prompt: build(
            env_logger::Builder::new()
                .is_test(true)
                .filter_level(log::LevelFilter::Info),
            Some(tx),
        ),
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            logger.log(
                &Record::builder()
                    .level(log::Level::Info)
                    .args(format_args!("filtered"))
                    .build(),
            );
            logger.log(
                &Record::builder()
                    .level(log::Level::Error)
                    .args(format_args!("USB timeout\nreading data"))
                    .build(),
            );
        });
    });
    logger.log(
        &Record::builder()
            .target(PROMPT)
            .level(log::Level::Info)
            .args(format_args!("Retry?"))
            .build(),
    );
    let lines: Vec<_> = rx.try_iter().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].ends_with("ERROR USB timeout\nreading data"));
    assert!(lines[1].ends_with("INFO  Retry?"));
}
