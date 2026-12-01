//! Reconnects a local stdio server when the file named by its
//! `metadata.restartOnFileChange` setting changes.

use crate::commands::{gateway::GatewayAppState, server_manager};
use crate::state::AppState;
use mcpmux_core::domain::config::UserSpaceConfig;
use notify_debouncer_mini::notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{new_debouncer, DebounceEventResult, Debouncer};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Manager};
use tokio::sync::{mpsc, watch, RwLock};
use tracing::warn;
use uuid::Uuid;

/// Quiet period after the last write before a change counts, so a writer can
/// finish replacing the file.
const SETTLE_DELAY: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct WatchTarget {
    space_id: Uuid,
    server_id: String,
    space_file: PathBuf,
    watched_file: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    modified: SystemTime,
    size: u64,
}

impl FileStamp {
    async fn read(path: &Path) -> Option<Self> {
        let metadata = tokio::fs::metadata(path).await.ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            modified: metadata.modified().ok()?,
            size: metadata.len(),
        })
    }
}

struct WatchState {
    /// Canonical parent directory. Watching the directory instead of the file
    /// keeps the watch alive when an editor replaces the file, and canonical
    /// paths match the event paths reported on every platform.
    directory: PathBuf,
    last: Option<FileStamp>,
}

/// Watched files and the OS watcher behind them. Nothing runs while no server
/// has a watch path.
struct ServerFileWatches {
    targets: HashMap<WatchTarget, WatchState>,
    directories: HashSet<PathBuf>,
    debouncer: Option<Debouncer<RecommendedWatcher>>,
    events: mpsc::UnboundedSender<Vec<PathBuf>>,
}

impl ServerFileWatches {
    fn new(events: mpsc::UnboundedSender<Vec<PathBuf>>) -> Self {
        Self {
            targets: HashMap::new(),
            directories: HashSet::new(),
            debouncer: None,
            events,
        }
    }

    /// Re-read every Space file, keeping the baseline of unchanged targets so a
    /// Space edit does not count as a change of the watched file.
    async fn reload(&mut self, spaces_dir: &Path, default_space: Uuid) {
        let mut targets = HashMap::new();
        for target in read_targets(spaces_dir, default_space).await {
            if let Some(state) = self.targets.remove(&target) {
                targets.insert(target, state);
                continue;
            }
            let Some(parent) = target.watched_file.parent() else {
                continue;
            };
            match tokio::fs::canonicalize(parent).await {
                Ok(directory) => {
                    let last = FileStamp::read(&target.watched_file).await;
                    targets.insert(target, WatchState { directory, last });
                }
                Err(error) => warn!(
                    "Cannot watch {:?} for server {}: {}",
                    target.watched_file, target.server_id, error
                ),
            }
        }
        self.targets = targets;
        self.sync_directories();
    }

    fn sync_directories(&mut self) {
        let wanted: HashSet<PathBuf> = self
            .targets
            .values()
            .map(|state| state.directory.clone())
            .collect();
        if wanted.is_empty() {
            self.debouncer = None;
            self.directories.clear();
            return;
        }
        if self.debouncer.is_none() {
            let events = self.events.clone();
            let handler = move |result: DebounceEventResult| match result {
                Ok(changes) => {
                    let paths = changes.into_iter().map(|change| change.path).collect();
                    // The receiver only closes when the app shuts down.
                    let _ = events.send(paths);
                }
                Err(error) => warn!("Server file watcher error: {}", error),
            };
            match new_debouncer(SETTLE_DELAY, handler) {
                Ok(debouncer) => self.debouncer = Some(debouncer),
                Err(error) => {
                    warn!("Cannot start server file watcher: {}", error);
                    return;
                }
            }
        }
        let Some(debouncer) = self.debouncer.as_mut() else {
            return;
        };
        let watcher = debouncer.watcher();
        self.directories.retain(|directory| {
            if wanted.contains(directory) {
                return true;
            }
            let _ = watcher.unwatch(directory);
            false
        });
        for directory in wanted {
            if self.directories.contains(&directory) {
                continue;
            }
            // A failed watch is retried on the next Space config change.
            match watcher.watch(&directory, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.directories.insert(directory);
                }
                Err(error) => warn!("Cannot watch {:?}: {}", directory, error),
            }
        }
    }

    /// Targets in the event directories whose file now exists with a new size
    /// or modification time. The stamp check skips events that changed
    /// nothing, such as touching a neighbouring file.
    async fn changed_targets(&mut self, event_paths: &[PathBuf]) -> Vec<WatchTarget> {
        let directories: HashSet<&Path> = event_paths.iter().filter_map(|p| p.parent()).collect();
        let candidates: Vec<WatchTarget> = self
            .targets
            .iter()
            .filter(|(_, state)| directories.contains(state.directory.as_path()))
            .map(|(target, _)| target.clone())
            .collect();

        let mut changed = Vec::new();
        for target in candidates {
            let current = FileStamp::read(&target.watched_file).await;
            let Some(state) = self.targets.get_mut(&target) else {
                continue;
            };
            if current.is_some() && current != state.last {
                state.last = current;
                changed.push(target);
            }
        }
        changed
    }
}

pub(crate) async fn watch_server_files(
    app: AppHandle,
    spaces_dir: PathBuf,
    default_space: Uuid,
    mut config_changed: watch::Receiver<()>,
) {
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let mut watches = ServerFileWatches::new(events_tx);
    watches.reload(&spaces_dir, default_space).await;

    loop {
        tokio::select! {
            changed = config_changed.changed() => {
                if changed.is_err() {
                    return;
                }
                watches.reload(&spaces_dir, default_space).await;
            }
            Some(paths) = events.recv() => {
                for target in watches.changed_targets(&paths).await {
                    spawn_refresh(&app, target);
                }
            }
        }
    }
}

/// Each reconnect runs in its own task, so a slow server start does not delay
/// changes to other servers.
fn spawn_refresh(app: &AppHandle, target: WatchTarget) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Arc<RwLock<server_manager::ServerManagerState>>>();
        let gateway = app.state::<Arc<RwLock<GatewayAppState>>>();
        let app_state = app.state::<AppState>();
        if let Err(error) = server_manager::refresh_watched_server(
            target.space_id,
            &target.server_id,
            &target.space_file,
            &target.watched_file,
            &state,
            &gateway,
            &app_state,
        )
        .await
        {
            warn!(
                "Could not restart watched server {} (watched {:?}): {}",
                target.server_id, target.watched_file, error
            );
        }
    });
}

async fn read_targets(spaces_dir: &Path, default_space: Uuid) -> Vec<WatchTarget> {
    let mut targets = Vec::new();
    let Ok(mut files) = tokio::fs::read_dir(spaces_dir).await else {
        return targets;
    };
    while let Ok(Some(file)) = files.next_entry().await {
        let path = file.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Ok(config) = serde_json::from_str::<UserSpaceConfig>(&text) else {
            continue;
        };
        let space_id = path
            .file_stem()
            .and_then(|stem| Uuid::try_parse(stem.to_str()?).ok())
            .unwrap_or(default_space);
        targets.extend(
            config
                .server_restart_files()
                .map(|(server_id, watched_file)| WatchTarget {
                    space_id,
                    server_id,
                    space_file: path.clone(),
                    watched_file: watched_file.to_path_buf(),
                }),
        );
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        directory: PathBuf,
        spaces: PathBuf,
        watched: PathBuf,
    }

    impl Fixture {
        async fn new() -> Self {
            let directory = std::env::temp_dir().join(format!("mcpmux-watch-{}", Uuid::new_v4()));
            let spaces = directory.join("spaces");
            let watched = directory.join("server-settings.json");
            tokio::fs::create_dir_all(&spaces).await.unwrap();
            tokio::fs::write(&watched, "{}").await.unwrap();
            Self {
                directory,
                spaces,
                watched,
            }
        }

        async fn write_space(&self, name: &str) -> PathBuf {
            let config = serde_json::json!({
                "mcpServers": {
                    "Local Server": {
                        "command": "fixture-server",
                        "metadata": { "restartOnFileChange": self.watched }
                    }
                }
            });
            let file = self.spaces.join(name);
            tokio::fs::write(&file, config.to_string()).await.unwrap();
            file
        }

        fn target(&self, space_id: Uuid, space_file: PathBuf) -> WatchTarget {
            WatchTarget {
                space_id,
                server_id: "localserver".into(),
                space_file,
                watched_file: self.watched.clone(),
            }
        }

        async fn event_paths(&self) -> Vec<PathBuf> {
            let directory = tokio::fs::canonicalize(&self.directory).await.unwrap();
            vec![directory.join("server-settings.json")]
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    #[tokio::test]
    async fn reload_maps_each_space_and_keeps_the_baseline() {
        let fixture = Fixture::new().await;
        let default_space = Uuid::new_v4();
        let other_space = Uuid::new_v4();
        let primary = fixture.write_space("local.json").await;
        let other = fixture.write_space(&format!("{other_space}.json")).await;
        let (events, _rx) = mpsc::unbounded_channel();
        let mut watches = ServerFileWatches::new(events);

        watches.reload(&fixture.spaces, default_space).await;
        tokio::fs::write(&fixture.watched, r#"{"enabled":true}"#)
            .await
            .unwrap();
        watches.reload(&fixture.spaces, default_space).await;

        let mut changed = watches.changed_targets(&fixture.event_paths().await).await;
        changed.sort_by_key(|target| target.space_id != default_space);
        assert_eq!(
            changed,
            [
                fixture.target(default_space, primary),
                fixture.target(other_space, other),
            ]
        );
        assert!(watches
            .changed_targets(&fixture.event_paths().await)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn missing_or_unrelated_files_do_not_restart() {
        let fixture = Fixture::new().await;
        fixture.write_space("local.json").await;
        let (events, _rx) = mpsc::unbounded_channel();
        let mut watches = ServerFileWatches::new(events);
        watches.reload(&fixture.spaces, Uuid::new_v4()).await;

        let elsewhere = vec![fixture.spaces.join("server-settings.json")];
        tokio::fs::write(&fixture.watched, "changed").await.unwrap();
        assert!(watches.changed_targets(&elsewhere).await.is_empty());

        tokio::fs::remove_file(&fixture.watched).await.unwrap();
        assert!(watches
            .changed_targets(&fixture.event_paths().await)
            .await
            .is_empty());

        watches.targets.clear();
        watches.sync_directories();
        assert!(watches.debouncer.is_none());
        assert!(watches.directories.is_empty());
    }

    #[tokio::test]
    async fn replacing_the_file_reports_the_target() {
        let fixture = Fixture::new().await;
        let default_space = Uuid::new_v4();
        let primary = fixture.write_space("local.json").await;
        let (events, mut rx) = mpsc::unbounded_channel();
        let mut watches = ServerFileWatches::new(events);
        watches.reload(&fixture.spaces, default_space).await;

        // Replace the file the way editors do: write a sibling, then rename.
        let staged = fixture.directory.join("server-settings.json.tmp");
        tokio::fs::write(&staged, r#"{"enabled":true}"#)
            .await
            .unwrap();
        tokio::fs::rename(&staged, &fixture.watched).await.unwrap();

        let changed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let paths = rx.recv().await.unwrap();
                let changed = watches.changed_targets(&paths).await;
                if !changed.is_empty() {
                    return changed;
                }
            }
        })
        .await
        .expect("the watcher reports the replaced file");
        assert_eq!(changed, [fixture.target(default_space, primary)]);
    }
}
