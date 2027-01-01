//! Launcher core for the Continental NAC head unit.
//!
//! Pure, I/O-free logic lives in [`launcher`], [`layout`], [`manifest`], and [`units`] so every
//! state transition and failure mode is tested on the PC with a caller-driven monotonic clock.

pub mod dbus;
pub mod firewall;
pub mod launcher;
pub mod layout;
pub mod manifest;
pub mod notice;
pub mod portal;
pub mod render;
pub mod settings;
pub mod sound;
pub mod units;
pub mod update;
pub mod view;
