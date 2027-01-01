//! Syringe: a FastFlag manager for the Roblox runtimes on Linux and Windows.

pub mod engine;
pub mod flags;
pub mod gui;
pub mod hotkeys;
pub mod runtimes;
pub mod scan;
pub mod scan_windows;
pub mod store;
#[cfg(windows)]
pub mod windows;
