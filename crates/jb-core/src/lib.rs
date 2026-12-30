//! capsula-jailbreak shared domain: the platform contract, the
//! scenario skeleton and everything both platforms need.
//!
//! The overlay goes into userdata (Rockchip) or data (Amlogic).
//! An optional stock OTA updates the active firmware slot first.
//! Configuration is embedded from resources/config.toml.
//!
//! The dependency layers: jb-cli (the binary: arguments, dispatch, UI)
//! → jb-rockchip / jb-amlogic (the platform domains and their
//! Backend+Platform implementations) → this crate (the contract:
//! `backend`, the speaker model registry `model`, the scenario
//! skeleton `scenario`, progress events, the overlay file set, the
//! capture storage, OTA download and configuration). USB transports
//! and image formats belong to the platform crates.

pub mod backend;
pub mod backup;
pub mod backup_catalog;
pub mod backup_store;
pub mod config;
pub mod firmware;
pub mod format;
pub mod model;
pub mod ota;
pub mod overlay;
pub mod progress;
pub mod report;
pub mod scenario;
pub mod session;
