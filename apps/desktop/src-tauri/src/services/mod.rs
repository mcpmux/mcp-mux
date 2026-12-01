//! Services module
//!
//! Background services for the desktop application.

pub mod file_watcher;
pub(crate) mod server_file_watcher;

pub use file_watcher::SpaceFileWatcher;
