//! The logic behind the macOS menu bar app, independent of AppKit so that it can be tested
//! without a GUI: what the menu says, what its commands run, and how settings are edited.
//!
//! The window-system shell is `src/shell.rs`, compiled on macOS only.

pub mod agents;
pub mod fields;
pub mod icon;
pub mod ipc;
pub mod menu;
pub mod probe;
pub mod runner;
pub mod settings;
