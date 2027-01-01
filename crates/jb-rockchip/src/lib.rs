//! The rockchip platform (RK3308): the domain (bring-up over the
//! rockusb loader personas, the full GPT dump, the ext4 userdata
//! overlay, WRITE_LBA flashing) plus the [`jb_core::backend::Backend`]
//! and [`jb_core::scenario::Platform`] implementations that drive the
//! shared scenario skeleton over this hardware.
//!
//! Limited compatibility uses the stock loader and a model-specific OTA.
//! Backup and restore from a backup require full read access.

pub mod backup;
pub mod firmware;
pub mod firstgen;
pub mod flash;
pub mod gpt;
mod inventory;
pub mod loader;
pub mod platform;
mod rkfw;
pub mod session;
pub mod userdata;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;
