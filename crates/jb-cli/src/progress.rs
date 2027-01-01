//! CLI progress: step lines through the unified logger, partitions as
//! indicatif bars.

use indicatif::{ProgressBar, ProgressStyle};
use jb_core::progress::Progress;
use std::cell::RefCell;
use std::sync::Mutex;

/// The active bar is global: the logger (logging.rs) must suspend its
/// rendering while writing a line (warnings from the domain crates
/// arrive mid-transfer too). At most one bar is active at a time —
/// exactly one scenario runs in process.
static ACTIVE_BAR: Mutex<Option<ProgressBar>> = Mutex::new(None);

pub(crate) fn active_bar() -> Option<ProgressBar> {
    ACTIVE_BAR.lock().ok()?.clone()
}

fn set_active_bar(bar: Option<ProgressBar>) {
    if let Ok(mut active) = ACTIVE_BAR.lock() {
        *active = bar;
    }
}

pub struct CliProgress {
    bar: RefCell<Option<ProgressBar>>,
}

impl CliProgress {
    pub fn new() -> Self {
        CliProgress {
            bar: RefCell::new(None),
        }
    }

    pub fn handle(&self, p: Progress) {
        match p {
            Progress::DeviceFound => {}
            Progress::WaitingForAdb => self.finish_bar(),
            Progress::AdbChecked(status) => status.log(),
            Progress::Step(msg) | Progress::WaitingForDevice { hint: msg, .. } => {
                self.finish_bar();
                log::info!("{msg}");
            }
            Progress::WriteStarted { .. }
            | Progress::VerifyStarted { .. }
            | Progress::Verified { .. }
            | Progress::Unverified { .. } => {}
            Progress::TransferStart { name, bytes } => {
                self.finish_bar();
                self.transfer(name, 0, bytes);
            }
            Progress::TransferProgress { name, done, total } => self.transfer(name, done, total),
            Progress::TransferDone { .. } => {
                self.finish_bar();
            }
        }
    }

    // A reconnect can interrupt the bar without restarting the transfer.
    fn transfer(&self, name: String, done: u64, total: u64) {
        let mut active = self.bar.borrow_mut();
        let bar = active.get_or_insert_with(|| {
            let pb = ProgressBar::new(total);
            pb.set_style(
                ProgressStyle::with_template(
                    "{msg} [{elapsed_precise}] {bar:30.cyan/blue} {bytes}/{total_bytes}",
                )
                .unwrap(),
            );
            pb.set_message(name);
            set_active_bar(Some(pb.clone()));
            pb
        });
        bar.set_position(done.min(total));
    }

    fn finish_bar(&self) {
        if let Some(b) = self.bar.borrow_mut().take() {
            b.finish_and_clear();
            set_active_bar(None);
        }
    }
}

impl Default for CliProgress {
    fn default() -> Self {
        Self::new()
    }
}

#[test]
fn progress_resumes_at_the_current_byte_after_a_reconnect() {
    let p = CliProgress::new();
    let send = |event| p.handle(event);
    send(Progress::TransferStart {
        name: "data".into(),
        bytes: 4096,
    });
    let wait = jb_core::progress::DeviceWait::begin("reconnect", &send);
    wait.finish(&send).unwrap();
    send(Progress::TransferProgress {
        name: "data".into(),
        done: 2048,
        total: 4096,
    });
    assert_eq!(p.bar.borrow().as_ref().unwrap().position(), 2048);
    send(Progress::TransferDone {
        name: "data".into(),
    });
    assert!(p.bar.borrow().is_none());
}
