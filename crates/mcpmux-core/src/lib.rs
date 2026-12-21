//! # McpMux Core Library
//!
//! Domain logic, entities, and business rules for McpMux.
//!
//! ## Modules
//!
//! - `branding` - Centralized branding constants (generated from branding.toml)
//! - `domain` - Core entities (Space, InstalledServer, FeatureSet, Client)
//! - `registry` - MCP server registry schema and types
//! - `repository` - Data access traits
//! - `service` - Domain services
//! - `application` - Application services with event emission
//! - `event_bus` - Central event distribution system

pub mod application;
pub mod branding;
pub mod domain;
pub mod event_bus;
pub mod log_redact;
pub mod registry;
pub mod repository;
pub mod service;

// Re-export commonly used types
pub use domain::*;
pub use repository::*;
pub use service::*;

// Event-driven architecture exports
pub use application::{
    ApplicationServices, ApplicationServicesBuilder, ClientAppService, PermissionAppService,
    ServerAppService, SpaceAppService,
};
pub use event_bus::{
    create_shared_event_bus, EventBus, EventReceiver, EventSender, SharedEventBus,
};

use std::path::{Path, PathBuf};

/// Get the path to a space's configuration file (relative to a base spaces directory).
///
/// `space_id` must parse as a UUID — IPC callers pass attacker-influenceable
/// strings, and joining them raw would allow path traversal (`../..`) or, on
/// Windows, full path replacement (`Path::join` with an absolute path
/// discards the base). The canonical hyphenated form of the *parsed* UUID is
/// used as the filename, never the raw input.
pub fn get_space_config_path(spaces_dir: &Path, space_id: &str) -> Result<PathBuf, uuid::Error> {
    let id = uuid::Uuid::parse_str(space_id)?;
    Ok(spaces_dir.join(format!("{}.json", id)))
}

/// Held while a process edits the Space config files of one spaces directory
/// (`<spaces_dir>/<space_id>.json`) or syncs rows from them. See
/// [`lock_space_files`].
#[must_use = "the lock is released when this is dropped"]
pub struct SpaceFilesLock {
    /// `None` where the filesystem cannot lock (see [`lock_space_files`]).
    _file: Option<std::fs::File>,
}

/// How long [`lock_space_files`] waits for another holder: less than a
/// control call's 30 s timeout, so a waiting request fails as "locked"
/// rather than as a daemon that did not answer.
const SPACE_FILES_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Lock the Space config files of `spaces_dir` against every other process
/// and task that takes this lock.
///
/// A desktop attached to a daemon and the daemon itself both read, change
/// and write these files, and each syncs its rows from them: without a lock
/// shared across processes one drops the other's edit, or installs a row the
/// other is creating. Every read-modify-write of a Space file, and the sync
/// that follows it, holds this.
///
/// It is an advisory lock (`flock`, `LockFileEx` on Windows) on
/// `<spaces_dir>/.space-files.lock`. Each call opens its own handle, so two
/// calls conflict within one process too: never take it twice on one path.
///
/// The only error is another holder keeping it past the wait
/// (`ErrorKind::TimedOut`). Where it cannot be taken at all (a read-only
/// directory, a filesystem without locks), edits go ahead unlocked, as they
/// did before there was a lock, with a warning.
pub async fn lock_space_files(spaces_dir: &Path) -> std::io::Result<SpaceFilesLock> {
    use fs2::FileExt;
    let path = spaces_dir.join(".space-files.lock");
    let unlocked = |e: std::io::Error| {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "cannot lock the Space config files; editing them unlocked"
        );
        Ok(SpaceFilesLock { _file: None })
    };
    if let Err(e) = std::fs::create_dir_all(spaces_dir) {
        return unlocked(e);
    }
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) => return unlocked(e),
    };
    let deadline = tokio::time::Instant::now() + SPACE_FILES_LOCK_WAIT;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(SpaceFilesLock { _file: Some(file) }),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
            {
                if tokio::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "the Space config files are still locked by another McpMux task \
                             ({}); try again",
                            path.display()
                        ),
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            // ENOLCK, EOPNOTSUPP and the like: this filesystem cannot lock.
            Err(e) => return unlocked(e),
        }
    }
}

#[cfg(test)]
mod space_files_lock_tests {
    use super::lock_space_files;

    #[tokio::test]
    async fn a_second_holder_waits_for_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let first = lock_space_files(dir.path()).await.unwrap();
        let path = dir.path().to_path_buf();
        let second = tokio::spawn(async move { lock_space_files(&path).await.map(|_| ()) });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!second.is_finished(), "the lock was taken twice");
        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the waiter never got the lock")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_directory_that_cannot_hold_the_lock_is_edited_unlocked() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_dir = dir.path().join("file");
        std::fs::write(&not_a_dir, b"").unwrap();
        // create_dir_all fails under a regular file: no lock, and no error.
        let _unlocked = lock_space_files(&not_a_dir.join("spaces")).await.unwrap();
    }
}
