//! The rockchip platform (RK3308): the domain (bring-up over the
//! rockusb loader personas, the full GPT dump, the ext4 userdata
//! overlay, WRITE_LBA flashing) plus the [`jb_core::backend::Backend`]
//! and [`jb_core::scenario::Platform`] implementations that drive the
//! shared scenario skeleton over this hardware.
//!
//! Speakers that cannot launch our RAM loader use the stock loader
//! after explicit consent. Backup and restore require full read access.
//! Restricted sessions can only format userdata explicitly without a backup.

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
