//! Proxima-Screen-editing runtime: screenshot-directory watcher, editor daemon,
//! clipboard and atomic save pipeline, plus the embedded Quickshell UI assets.
#![forbid(unsafe_code)]

pub mod cli;
pub mod clipboard;
pub mod config;
pub mod daemon;
pub mod ipc;
pub mod paths;
pub mod proc;
pub mod protocol;
pub mod save;
pub mod session;
pub mod snapshot;
pub mod source;
pub mod tray;
pub mod ui_assets;
pub mod watcher;
