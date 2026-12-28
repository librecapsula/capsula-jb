//! The rockchip platform (RK3308): the domain (bring-up over the
//! rockusb loader personas, the full GPT dump, the ext4 userdata
//! overlay, WRITE_LBA flashing) plus the [`jb_core::backend::Backend`]
//! and [`jb_core::scenario::Platform`] implementations that drive the
//! shared scenario skeleton over this hardware.
//!
//! Speakers that cannot launch our RAM loader use the stock loader
//! after explicit consent. Their dump is partial (0xCC above the
//! 32 MiB read mask) and userdata is always built from scratch.

pub mod backup;
pub mod firmware;
pub mod firstgen;
pub mod flash;
pub mod gpt;
pub mod loader;
pub mod platform;
mod rkfw;
pub mod session;
pub mod userdata;
