//! NIRULINK: take over the session of another NIRUX machine in the same
//! tailnet (`nirux handoff HOST`). See README.md for the model and the
//! security notes.

pub mod activity;
pub mod apps;
pub mod browser;
pub mod clipboard;
pub mod config;
pub mod cont;
pub mod dbus;
pub mod files;
pub mod fleet;
pub mod handoff;
pub mod index;
pub mod launch;
pub mod localapi;
pub mod net;
pub mod pins;
pub mod pinsync;
pub mod serve;
pub mod trust;
pub mod wm;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
