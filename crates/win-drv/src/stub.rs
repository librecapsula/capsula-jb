//! Non-Windows stub: USB needs no driver binding on macOS/Linux.
use std::path::PathBuf;

pub struct Session;

impl Session {
    pub fn start(_target: crate::Target) -> anyhow::Result<Self> {
        Ok(Session)
    }
}

pub fn pause_if_own_console() {}

pub fn fix_cwd_if_system32() -> Option<PathBuf> {
    None
}
