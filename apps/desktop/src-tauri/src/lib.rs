//! McpMux Desktop Application
//!
//! Centralized MCP Server Management Desktop Application

use mcpmux_core::branding;
use std::io::IsTerminal;
use std::sync::Arc;
use tauri::{Emitter, Manager};
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

mod commands;
mod daemon_events;
#[cfg(target_os = "linux")]
mod linux_graphics;
mod services;
mod state;
mod tray;

// Re-export deep link handler
use commands::oauth::{route_or_buffer_deep_link, PendingInitialDeepLink};

use commands::gateway::{GatewayAppState, PendingPortConflict};
use commands::server_manager::ServerManagerState;
use state::AppState;

/// Application identifier - read from tauri.conf.json at build time
/// Single source of truth: tauri.conf.json -> build.rs -> env!()
const APP_IDENTIFIER: &str = env!("TAURI_APP_IDENTIFIER");

/// Get the app local data directory (same as Tauri's app_local_data_dir)
///
/// Uses Local (not Roaming) because our data is machine-specific:
/// - Database contains machine-specific server paths
/// - Logs are machine-specific
/// - Large files shouldn't roam in enterprise environments
///
/// Uses APP_IDENTIFIER from tauri.conf.json (via build.rs) for consistency.
/// - Windows: %LOCALAPPDATA%/<identifier>/
/// - macOS: ~/Library/Application Support/<identifier>/
/// - Linux: ~/.local/share/<identifier>/
fn get_app_data_dir() -> std::path::PathBuf {
    // E2E builds only: keep test runs out of the user's real profile.
    #[cfg(feature = "e2e")]
    if std::env::var_os("MCPMUX_E2E_TEST").is_some() {
        if let Some(path) = std::env::var_os("MCPMUX_E2E_DATA_DIR") {
            if !path.is_empty() {
                return path.into();
            }
        }
    }

    dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(APP_IDENTIFIER)
}

/// Get the logs directory path (under app data directory)
fn get_logs_dir() -> std::path::PathBuf {
    get_app_data_dir().join("logs")
}

/// Initialize tracing for the application with console and file logging
///
/// Thin wrapper around [`mcpmux_runtime::init_tracing`] that picks the
/// desktop-shaped `LogSink` (daily rotating files under the app's data
/// directory). Kept as a local helper because the desktop's path
/// resolution uses Tauri-specific constants (the app identifier + data
/// directory from `app_local_data_dir`).
///
/// - Console: colored, compact format
/// - File: daily rotation in ~/.local/share/mcpmux/logs/ (Linux)
///   or %LOCALAPPDATA%/mcpmux/logs/ (Windows)
fn init_tracing() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    // Load .env file if present (development builds only). A release build must
    // not pick up settings from a .env in whatever directory it was launched
    // from (dotenv also searches every parent directory).
    #[cfg(debug_assertions)]
    {
        dotenvy::dotenv().ok();
        dotenvy::from_filename("../.env").ok(); // apps/desktop/.env when run from src-tauri
    }

    let logs_dir = get_logs_dir();
    let sink = mcpmux_runtime::LogSink::DailyRolling {
        dir: logs_dir,
        prefix: branding::LOG_PREFIX.to_string(),
    };
    let cfg = mcpmux_runtime::TracingConfig {
        sink,
        filter: mcpmux_runtime::default_filter(),
        console_ansi: std::io::stdout().is_terminal(),
    };
    mcpmux_runtime::init_tracing(&cfg)
}

/// Environment variable that forces the desktop to attach to a running
/// daemon instead of owning the data directory.
///
/// The value is the daemon's data directory (the socket is derived from it),
/// or the socket path itself when it ends in `.sock` / `.pipe`.
pub const ATTACH_ENV: &str = "MCPMUX_ATTACH";

/// Decide which backend the desktop uses.
///
/// The daemon holds an exclusive lock on its data directory, so the two
/// modes are mutually exclusive by construction. The rules are:
///
/// * `MCPMUX_ATTACH` is set → attach to that daemon. If it does not answer
///   yet, attach anyway (the UI offers to start it) but never fall back to
///   opening the database it owns.
/// * a daemon answers on this data directory's control socket → attach.
/// * otherwise → own the data directory. Only when that fails because the
///   lock is held, and a daemon then answers, attach to it; every other
///   failure (locked keychain, failed migration, ...) is reported as is.
///
/// A daemon too old to serve the management methods the app needs is
/// refused with an explanation instead of failing call by call later.
/// Whether an `MCPMUX_ATTACH` value names the daemon's control endpoint
/// rather than its data directory: a `.sock`/`.pipe` file, or a Windows
/// named pipe (`\\.\pipe\mcpmux-<id>`, which has no extension).
fn names_control_endpoint(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with(r"\\.\pipe\") || lower.starts_with("//./pipe/") {
        return true;
    }
    std::path::Path::new(raw)
        .extension()
        .is_some_and(|e| e == "sock" || e == "pipe")
}

fn resolve_backend(data_dir: std::path::PathBuf) -> anyhow::Result<AppState> {
    if let Some(raw) = std::env::var_os(ATTACH_ENV) {
        let raw = raw.to_string_lossy().to_string();
        if raw.trim().is_empty() {
            anyhow::bail!("{ATTACH_ENV} is set but empty");
        }
        let path = std::path::PathBuf::from(raw.trim());
        let (dir, socket) = if names_control_endpoint(raw.trim()) {
            (None, Some(path))
        } else {
            (Some(path), None)
        };
        let status = match probe_daemon(dir.as_deref(), socket.as_deref()) {
            Ok(status) => Some(require_attach_api(status)?),
            Err(e) => {
                warn!("[Startup] {ATTACH_ENV} daemon is not answering yet ({e}); attaching anyway");
                None
            }
        };
        return AppState::attach(dir.as_deref(), socket.as_deref(), status.as_ref())
            .map_err(|e| anyhow::anyhow!("cannot attach to the McpMux daemon: {e}"));
    }

    if let Ok(status) = probe_daemon(Some(&data_dir), None) {
        let status = require_attach_api(status)?;
        return AppState::attach(Some(&data_dir), None, Some(&status));
    }

    match AppState::new(data_dir.clone()) {
        Ok(state) => Ok(state),
        Err(local_err) if is_lock_held(&local_err) => {
            info!(
                error = %local_err,
                "[Startup] The data directory is locked — looking for a daemon to attach to"
            );
            match probe_daemon(Some(&data_dir), None) {
                Ok(status) => {
                    let status = require_attach_api(status)?;
                    AppState::attach(Some(&data_dir), None, Some(&status))
                }
                Err(probe_err) => Err(anyhow::anyhow!(
                    "{local_err}, and no McpMux daemon answers on its control socket \
                     ({probe_err})"
                )),
            }
        }
        Err(local_err) => Err(local_err),
    }
}

/// Whether the local backend failed only because another process holds the
/// data-directory lock.
fn is_lock_held(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<mcpmux_runtime::RuntimeError>()
            .is_some_and(mcpmux_runtime::RuntimeError::is_lock_held)
    })
}

/// Ask the daemon behind `data_dir` / `socket` for its status.
fn probe_daemon(
    data_dir: Option<&std::path::Path>,
    socket: Option<&std::path::Path>,
) -> anyhow::Result<mcpmux_control::DaemonStatus> {
    tauri::async_runtime::block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut client =
                mcpmux_control_client::ControlClient::connect(data_dir, socket).await?;
            client
                .call_typed::<mcpmux_control::DaemonStatus>(
                    mcpmux_control::Method::Status,
                    serde_json::json!({}),
                )
                .await
        })
        .await
        .map_err(|_| anyhow::anyhow!("the daemon did not answer within 3s"))?
    })
}

/// Refuse a daemon that predates the management methods this app calls.
fn require_attach_api(
    status: mcpmux_control::DaemonStatus,
) -> anyhow::Result<mcpmux_control::DaemonStatus> {
    if status.attach_api < mcpmux_control::ATTACH_API_VERSION {
        anyhow::bail!(
            "the running McpMux daemon (mcpmuxd {}, pid {}) is too old for this app to \
             attach to. Update mcpmuxd, or stop it to let the app own the data directory.",
            status.version,
            status.pid
        );
    }
    Ok(status)
}

/// Tell the user why McpMux can't start — a window that never appears
/// explains nothing — and quit once they dismiss the message. Used when the
/// runtime refuses to start, e.g. because the OS keychain holding the
/// master key is locked.
fn show_startup_error(app: &tauri::AppHandle, message: &str) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
    let handle = app.clone();
    app.dialog()
        .message(format!("McpMux couldn't start.\n\n{message}"))
        .title(branding::DISPLAY_NAME)
        .kind(MessageDialogKind::Error)
        .show(move |_| handle.exit(1));
}

/// Get app version (compiled into the binary)
#[tauri::command]
fn get_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Get the on-disk bundle version (macOS only).
///
/// After a Homebrew Cask upgrade, the `.app` bundle on disk has the new version
/// but the running process still has the old compiled-in version. Comparing
/// `get_version()` with `get_bundle_version()` lets the frontend detect this
/// mismatch and prompt the user to restart.
#[tauri::command]
fn get_bundle_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        // Read CFBundleShortVersionString from the running app's Info.plist
        let exe = std::env::current_exe().ok()?;
        // exe is typically: Foo.app/Contents/MacOS/Foo
        let contents_dir = exe.parent()?.parent()?;
        let plist_path = contents_dir.join("Info.plist");
        let plist = std::fs::read_to_string(&plist_path).ok()?;

        // Simple extraction — avoids adding a plist parsing dependency.
        // Looks for <key>CFBundleShortVersionString</key>\n<string>X.Y.Z</string>
        let key = "CFBundleShortVersionString";
        let key_pos = plist.find(key)?;
        let after_key = &plist[key_pos + key.len()..];
        let string_start = after_key.find("<string>")? + "<string>".len();
        let string_end = after_key[string_start..].find("</string>")?;
        Some(
            after_key[string_start..string_start + string_end]
                .trim()
                .to_string(),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Get the path to the logs directory
#[tauri::command]
fn get_logs_path() -> String {
    get_logs_dir().to_string_lossy().to_string()
}

/// Open the logs directory in the system file explorer
#[tauri::command]
async fn open_logs_folder() -> Result<(), String> {
    let logs_dir = get_logs_dir();

    // Create directory if it doesn't exist
    if !logs_dir.exists() {
        std::fs::create_dir_all(&logs_dir)
            .map_err(|e| format!("Failed to create logs directory: {}", e))?;
    }

    // Open in system file explorer
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(&logs_dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {}", e))?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&logs_dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {}", e))?;
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&logs_dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {}", e))?;
    }

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Before anything spawns a thread (tracing's file writer, Tauri): this
    // forks an EGL probe and may switch WebKit to Mesa's software renderer so
    // an unsupported GPU can't crash it at startup (#237).
    #[cfg(target_os = "linux")]
    let graphics = linux_graphics::configure(&get_app_data_dir().join("graphics-probe"));

    // Keep the guard alive for the entire program - dropping it stops file logging
    let _log_guard = init_tracing();

    let logs_dir = get_logs_dir();
    info!(
        "Starting {} Desktop v{}",
        branding::DISPLAY_NAME,
        env!("CARGO_PKG_VERSION")
    );
    info!("Logs directory: {}", logs_dir.display());
    #[cfg(target_os = "linux")]
    linux_graphics::log(&graphics);

    tauri::Builder::default()
        // single_instance MUST be registered BEFORE deep_link so its `deep-link`
        // feature can forward cold-start URLs (Windows argv[1]) through the
        // deep_link plugin's on_open_url handler. Registering deep_link first
        // orphans the initial URL — no on_open_url fires, no consent popup.
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            // Fires when a SECOND instance is launched (e.g. browser deep link
            // click while mcpmux is already running). The `deep-link` feature
            // on this plugin hands argv off to the deep_link plugin's
            // on_open_url on cold-start; this callback only needs to focus
            // the window and handle any deep-link arg that single-instance
            // did NOT forward (belt-and-suspenders for platforms or versions
            // where the auto-forward doesn't trigger).
            info!("Second instance detected, focusing existing window");
            info!("Args: {:?}, CWD: {:?}", args, cwd);

            for arg in &args {
                if branding::is_deep_link(arg) {
                    info!("Deep link received via second instance: {}", arg);
                    route_or_buffer_deep_link(app, arg);
                }
            }

            if let Some(window) = app.get_webview_window("main") {
                if let Err(e) = window.show() {
                    warn!("Failed to show window: {}", e);
                }
                if let Err(e) = window.unminimize() {
                    warn!("Failed to unminimize window: {}", e);
                }
                if let Err(e) = window.set_focus() {
                    warn!("Failed to focus window: {}", e);
                }
            } else {
                warn!("Main window not found");
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]), // Start minimized to tray
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            info!("Initializing application state...");

            // Get data directory (Local, not Roaming - machine-specific data).
            // The runtime takes ownership of the path; nothing else needs it.
            let data_dir = get_app_data_dir();

            // Decide the backend: attach to a running daemon when one is
            // there, otherwise own the data directory.
            //
            // The daemon holds an exclusive lock on its data directory, so
            // the two modes are mutually exclusive by construction: when the
            // daemon owns it, the app must not open the database.
            let state = match resolve_backend(data_dir.clone()) {
                Ok(state) => state,
                Err(e) => {
                    error!("Failed to initialize application state: {}", e);
                    show_startup_error(app.handle(), &e.to_string());
                    return Ok(());
                }
            };

            let attached = state.is_attached();
            if attached {
                info!("[Startup] Attached to a running McpMux daemon");
            } else {
                info!("[Startup] Owning the data directory at {:?}", data_dir);
            }

            app.manage(state);

            // In the attached mode the daemon owns the state and is also the
            // one that emits the domain events. Subscribe to its event
            // stream so a change made anywhere — the GUI, the CLI, another
            // client — reaches this window.
            {
                let app_state: tauri::State<'_, AppState> = app.state();
                if let Some(client) = app_state.control_client() {
                    daemon_events::start_daemon_event_bridge(app.handle(), client.clone());
                }
            }

            // Backfill the auto-seeded Default FeatureSet for any space that
            // predates the seeding code path. Runs once per app boot; idempotent.
            //
            // Must run inside an async context (the repo uses tokio locks
            // internally) — the setup closure runs before the user-facing
            // tokio runtime starts, so we use Tauri's own runtime here.
            //
            // The repositories are trait objects, so the same code works
            // whether the app owns the database or talks to a daemon.
            // Attached, the daemon backfills at its own startup, and these
            // calls would go over the socket and block the window on a busy
            // daemon.
            if !app.state::<AppState>().is_attached() {
                let app_state_for_backfill: tauri::State<'_, AppState> = app.state();
                // We can't borrow `app_state_for_backfill` across the await
                // inside block_on, so snapshot the two repo handles we need.
                let fs_repo = app_state_for_backfill.feature_set_repository.clone();
                let space_repo = app_state_for_backfill.space_repository.clone();
                tauri::async_runtime::block_on(async move {
                    let spaces = space_repo.list().await.unwrap_or_default();
                    for s in &spaces {
                        if let Err(e) =
                            fs_repo.ensure_builtin_for_space(&s.id.to_string()).await
                        {
                            warn!(
                                space_id = %s.id,
                                space_name = %s.name,
                                error = %e,
                                "[Startup] failed to backfill Default FS",
                            );
                        }
                    }
                    info!(
                        "[Startup] Default FS backfill complete across {} space(s)",
                        spaces.len()
                    );
                });
            }

            // Create event bus and ServerAppService
            let app_state: tauri::State<'_, AppState> = app.state();
            let event_bus = app_state.event_bus();
            let event_sender = event_bus.sender();

            let server_app_service = mcpmux_core::ServerAppService::new(
                app_state.installed_server_repository.clone(),
                Some(app_state.server_feature_repository_core.clone()),
                Some(app_state.credential_repository.clone()),
                event_sender,
            )
            .with_credential_profile_repo(app_state.credential_profile_repository.clone())
            .with_outbound_oauth_repo(app_state.outbound_oauth_repository.clone());

            let managed_app_service = Arc::new(RwLock::new(Some(server_app_service)));
            app.manage(managed_app_service);

            // Create gateway state and auto-start gateway
            let gateway_state = Arc::new(RwLock::new(GatewayAppState {
                managed_by_daemon: app_state.is_attached(),
                ..GatewayAppState::default()
            }));

            // Create server manager state (will be initialized when gateway starts)
            let server_manager_state = Arc::new(RwLock::new(ServerManagerState::default()));

            // The runtime owns the gateway bootstrap (repos + key + JWT).
            // Clone the runtime out so the `'static` async block can carry
            // it without borrowing from `app`'s lifetime. Same for the
            // other Tauri-owned handles it needs.
            //
            // In the attached mode there is no runtime: the daemon owns the
            // database, the lock and the gateway. The desktop only drives it.
            let runtime = app_state.runtime().cloned();
            let port_service = app_state.gateway_port_service().clone();
            let settings_repo = app_state.settings_repository.clone();

            // Auto-start gateway on app launch
            let gw_state_clone = gateway_state.clone();
            let sm_state_clone = server_manager_state.clone();
            let app_handle_for_sm = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // In the attached mode the daemon runs the gateway. Starting
                // a second one here would fight it for the port and split
                // the server registry the clients see.
                let Some(runtime) = runtime else {
                    info!("[Gateway] Attached to a daemon — the daemon owns the gateway");
                    return;
                };

                // Check if auto-start is enabled
                if !port_service.get_auto_start().await {
                    info!("[Gateway] Auto-start disabled, skipping");
                    return;
                }

                // Strict port probe — if the preferred port is busy, defer
                // to the user instead of silently binding to a random port.
                // IDE configs assume the configured port, so a silent
                // fallback breaks every connected client.
                let persisted = port_service.load_persisted_port().await;
                let (preferred_port, source): (u16, &'static str) = match persisted {
                    Some(p) => (p, "configured"),
                    None => (mcpmux_core::DEFAULT_GATEWAY_PORT, "default"),
                };

                // A busy port is usually transient on launch: when the app
                // updates in place, the OS relaunches the new build before the
                // prior process has finished releasing its gateway listener.
                // Probe with backoff before treating the port as a real
                // conflict — a genuine conflict (another app owns the port)
                // stays busy for the whole window and still surfaces the prompt.
                if !mcpmux_core::service::wait_for_port_available(
                    preferred_port,
                    mcpmux_core::service::AUTOSTART_PORT_WAIT,
                )
                .await
                {
                    warn!(
                        "[Gateway] Auto-start preferred port {} ({}) still unavailable after waiting — deferring to user",
                        preferred_port, source
                    );
                    {
                        let mut state = gw_state_clone.write().await;
                        state.pending_port_conflict = Some(PendingPortConflict {
                            preferred_port,
                            source,
                        });
                    }
                    // Emit in case the UI is already listening; the UI also
                    // checks via `get_pending_port_conflict` on mount.
                    let _ = app_handle_for_sm.emit(
                        "gateway-autostart-port-conflict",
                        serde_json::json!({
                            "preferredPort": preferred_port,
                            "source": source,
                        }),
                    );
                    return;
                }

                // Persist default port on first run so the Settings UI
                // reflects the active choice.
                if persisted.is_none() {
                    if let Err(e) = port_service.save_port(preferred_port).await {
                        warn!("[Gateway] Failed to persist default port: {}", e);
                    }
                }

                let final_port = preferred_port;
                let public_base_url = crate::commands::gateway::load_public_base_url_from_repo(&settings_repo).await;
                let url = crate::commands::gateway::advertised_base_url(public_base_url.as_deref(), final_port);
                // Bind all interfaces when the user opted into network access so other
                // devices on the LAN can reach the gateway; loopback-only otherwise.
                let network_access =
                    crate::commands::gateway::load_network_access_from_repo(&settings_repo).await;
                let auth_disabled =
                    crate::commands::gateway::load_gateway_auth_disabled_from_repo(&settings_repo)
                        .await;
                let local_url = format!("http://localhost:{}", final_port);
                info!("Auto-starting gateway on {} (advertising {})", local_url, url);

                // Build the gateway through the runtime. The runtime owns
                // master key + JWT secret loading + repository wiring, so
                // we only need the resolved config here.
                let gw_config = mcpmux_gateway::GatewayConfig {
                    host: crate::commands::gateway::bind_host_for(network_access).to_string(),
                    port: final_port,
                    public_base_url: public_base_url.clone(),
                    enable_cors: true,
                };

                let server = match runtime.build_gateway_server(gw_config).await {
                    Ok(server) => server,
                    Err(e) => {
                        warn!("[Gateway] Failed to build gateway: {}", e);
                        return;
                    }
                };

                if auth_disabled {
                    server.state().write().await.set_auth_disabled(true);
                }

                let gw_inner_state = server.state();

                // Get services from gateway
                let pool_service = server.pool_service();
                let feature_service = server.feature_service();
                let server_manager_arc = server.server_manager();
                let event_emitter = server.event_emitter();
                let grant_service = server.grant_service();
                let session_roots = server.session_roots();
                let approval_broker = server.approval_broker();

                // Wire the approval broker to the desktop event bus so
                // write meta tools can prompt the React dialog. Without
                // this, every write surfaces as "no desktop attached".
                crate::commands::gateway::attach_approval_publisher(
                    &approval_broker,
                    app_handle_for_sm.clone(),
                )
                .await;

                // Start domain event bridge
                crate::commands::gateway::start_domain_event_bridge(&app_handle_for_sm, gw_inner_state.clone());

                // Subscribe to OAuth completion events
                let oauth_completion_rx = pool_service.oauth_manager().subscribe();

                info!(
                    "[Gateway] Auto-start services resolved — port={}, server_manager={:p}",
                    final_port, &*server_manager_arc
                );

                // Wire ServerManager into state + spawn OAuth handler +
                // periodic refresh. Shared with start_gateway command so
                // both paths leave the app in an identical post-start
                // configuration.
                crate::commands::gateway::init_gateway_runtime(
                    pool_service.clone(),
                    server_manager_arc.clone(),
                    oauth_completion_rx,
                    sm_state_clone.clone(),
                )
                .await;

                // Note: Auto-connect happens in the frontend via useEffect calling connect_all_enabled_servers

                let handle = server.spawn();

                let mut state = gw_state_clone.write().await;
                state.running = true;
                state.url = Some(url.clone());
                state.bound_port = Some(final_port);
                state.handle = Some(handle);
                state.gateway_state = Some(gw_inner_state);
                state.pool_service = Some(pool_service);
                state.feature_service = Some(feature_service);
                state.event_emitter = Some(event_emitter);
                state.grant_service = Some(grant_service);
                state.approval_broker = Some(approval_broker);
                state.session_roots = Some(session_roots);

                info!(
                    "Gateway auto-started successfully on {} - GrantService initialized: {}",
                    url,
                    state.grant_service.is_some()
                );

                // Broadcast the started event to the webview. Must happen
                // even on auto-start so the status-bar footer and every
                // other subscriber reflect the running gateway.
                if let Err(e) = app_handle_for_sm.emit(
                    "gateway-changed",
                    serde_json::json!({
                        "action": "started",
                        "url": url,
                        "port": final_port,
                    }),
                ) {
                    warn!("[Gateway] Failed to emit gateway-changed(started): {}", e);
                }
            });

            app.manage(gateway_state);
            app.manage(server_manager_state);

            // Start file watcher for user space config files (hot-reload)
            {
                let app_state: tauri::State<'_, AppState> = app.state();
                let spaces_dir = app_state.spaces_dir().to_path_buf();
                let installed_repo = app_state.installed_server_repository.clone();
                let space_repo = app_state.space_repository.clone();
                let app_handle_for_watcher = app.handle().clone();

                // Use the well-known default space UUID
                // This is created by the initial migration (001_initial.sql)
                let default_space_id = "00000000-0000-0000-0000-000000000001".to_string();

                tauri::async_runtime::spawn(async move {

                    // Create file watcher with UI event emitter
                    match services::SpaceFileWatcher::new(
                        spaces_dir.clone(),
                        Arc::new(mcpmux_core::application::UserSpaceSyncService::new(installed_repo)),
                        default_space_id,
                        space_repo,
                        Some(move |space_id: &str, result: &mcpmux_core::application::SyncResult| {
                            // Emit event to refresh UI
                            if result.has_changes() {
                                if let Err(e) = app_handle_for_watcher.emit("space-servers-updated", serde_json::json!({
                                    "space_id": space_id,
                                    "added": result.added,
                                    "updated": result.updated,
                                    "removed": result.removed,
                                })) {
                                    warn!("[FileWatcher] Failed to emit event: {}", e);
                                }
                            }
                        }),
                    ) {
                        Ok(_watcher) => {
                            info!("[FileWatcher] Started watching: {:?}", spaces_dir);
                            // Keep watcher alive - it will run until app exits
                            // The watcher is kept in the spawned task's scope
                            std::future::pending::<()>().await;
                        }
                        Err(e) => {
                            warn!("[FileWatcher] Failed to start: {}", e);
                        }
                    }
                });
            }

            // Start periodic log cleanup task
            {
                // The manager is read again on every run: attached, it follows
                // the daemon's log directory, which may change after startup.
                let app_handle_for_cleanup = app.handle().clone();
                let settings_repo_for_cleanup = app_state.settings_repository.clone();

                tauri::async_runtime::spawn(async move {
                    use mcpmux_core::AppSettingsService;

                    let settings = AppSettingsService::new(settings_repo_for_cleanup);

                    // Run cleanup once at startup
                    let retention_days = settings.get_log_retention_days().await;
                    if retention_days > 0 {
                        info!(
                            "[LogCleanup] Running startup cleanup (retention: {} days)",
                            retention_days
                        );
                        let log_manager =
                            app_handle_for_cleanup.state::<AppState>().server_log_manager();
                        match log_manager.cleanup_logs_older_than(retention_days).await {
                            Ok(n) if n > 0 => {
                                info!("[LogCleanup] Startup cleanup removed {} file(s)", n)
                            }
                            Ok(_) => debug!("[LogCleanup] No old log files to clean up"),
                            Err(e) => warn!("[LogCleanup] Startup cleanup failed: {}", e),
                        }
                    }

                    // Then run every 24 hours
                    let mut interval =
                        tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
                    interval.tick().await; // skip the first immediate tick (already ran above)

                    loop {
                        interval.tick().await;
                        let days = settings.get_log_retention_days().await;
                        if days > 0 {
                            let log_manager =
                                app_handle_for_cleanup.state::<AppState>().server_log_manager();
                            match log_manager.cleanup_logs_older_than(days).await {
                                Ok(n) if n > 0 => {
                                    info!("[LogCleanup] Periodic cleanup removed {} file(s)", n)
                                }
                                Ok(_) => {}
                                Err(e) => warn!("[LogCleanup] Periodic cleanup failed: {}", e),
                            }
                        }
                    }
                });
            }

            // Setup system tray
            tray::setup_tray(app.handle())?;

            // Setup window close event handler for close-to-tray behavior
            if let Some(main_window) = app.get_webview_window("main") {
                let app_handle = app.handle().clone();
                let settings_repo = app_state.settings_repository.clone();

                main_window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        // Check if close-to-tray is enabled
                        let app_handle_clone = app_handle.clone();
                        let settings_clone = settings_repo.clone();

                        tauri::async_runtime::spawn(async move {
                            match settings_clone.get("ui.close_to_tray").await {
                                Ok(Some(value)) if value == "true" => {
                                    // Close to tray - hide window instead of closing
                                    info!("[Window] Close requested, hiding to tray");
                                    if let Some(window) = app_handle_clone.get_webview_window("main") {
                                        let _ = window.hide();
                                    }
                                }
                                Ok(Some(value)) if value == "false" => {
                                    // Actually close the app
                                    info!("[Window] Close requested, exiting app");
                                    app_handle_clone.exit(0);
                                }
                                _ => {
                                    // Default behavior: close to tray
                                    info!("[Window] Close requested (default), hiding to tray");
                                    if let Some(window) = app_handle_clone.get_webview_window("main") {
                                        let _ = window.hide();
                                    }
                                }
                            }
                        });

                        // Always prevent default close to handle it asynchronously
                        api.prevent_close();
                    }
                });

                // Check if app should start hidden (auto-launch with --hidden flag)
                if commands::should_start_hidden() {
                    info!("[Window] Starting hidden (--hidden flag present)");
                    let _ = main_window.hide();
                }
            }

            // Enable auto-start on first launch if not already configured.
            // The OS-level autostart is only set if not previously enabled/disabled by the user.
            // This ensures fresh installs get autostart without requiring manual Settings toggle.
            {
                let autostart_manager: tauri::State<'_, tauri_plugin_autostart::AutoLaunchManager> = app.state();
                match autostart_manager.is_enabled() {
                    Ok(false) => {
                        // Check if user has ever explicitly configured autostart
                        let app_state: tauri::State<'_, AppState> = app.state();
                        let was_configured = tauri::async_runtime::block_on(async {
                            app_state.settings_repository
                                .get("startup.autostart_configured")
                                .await
                                .ok()
                                .flatten()
                                .is_some()
                        });

                        if !was_configured {
                            // First launch: enable autostart and mark as configured
                            if let Err(e) = autostart_manager.enable() {
                                warn!("[Autostart] Failed to enable on first launch: {}", e);
                            } else {
                                info!("[Autostart] Enabled on first launch");
                            }
                            tauri::async_runtime::block_on(async {
                                let _ = app_state.settings_repository
                                    .set("startup.autostart_configured", "true")
                                    .await;
                            });
                        }
                    }
                    Ok(true) => {
                        info!("[Autostart] Already enabled");
                    }
                    Err(e) => {
                        warn!("[Autostart] Failed to check status: {}", e);
                    }
                }
            }

            // Register deep link protocol in OS (Windows registry / Linux xdg-mime)
            // NSIS writes to HKCU, MSI writes to HKLM — both register during install.
            // This register_all() call is a safety net for dev mode and edge cases
            // (e.g. AppImage on Linux, portable installs).
            #[cfg(any(windows, target_os = "linux"))]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                if let Err(e) = app.deep_link().register_all() {
                    warn!("[DeepLink] Failed to register protocol schemes: {}", e);
                } else {
                    info!("[DeepLink] Protocol schemes registered successfully");
                }
            }

            // Register deep link handler for when app receives URLs
            #[cfg(desktop)]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                let app_handle = app.handle().clone();

                // Buffer state for cold-start URLs that arrive before the
                // frontend listener is registered (the common Windows case:
                // browser → mcpmux:// → new mcpmux.exe with URL in argv[1]).
                app.manage(PendingInitialDeepLink::default());

                // Route URLs through the buffer-aware helper so cold-start
                // URLs are held until the webview signals ready via
                // `flush_pending_deep_link`.
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        info!(
                            "[DeepLink] Received URL: {}",
                            mcpmux_core::log_redact::url_for_log(url.as_str())
                        );
                        route_or_buffer_deep_link(&app_handle, url.as_str());
                    }
                });
            }

            // Terminal-close / Ctrl+C graceful shutdown.
            //
            // Without this, when the user hits Ctrl+C on `pnpm run dev` or
            // closes the terminal window, the process dies before axum
            // can drain and release the TCP socket. On a fast restart the
            // kernel may still have the listener bound, so the next run
            // fails with "port in use".
            //
            // We translate every termination signal into `app_handle.exit(0)`
            // which fires `RunEvent::ExitRequested` — the existing handler
            // below then runs the gateway's graceful shutdown.
            //
            // Windows console control events (CTRL_CLOSE_EVENT,
            // CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT) give the process
            // ~5 seconds before force-kill, which is plenty for the
            // ~2.5s graceful drain downstream.
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    #[cfg(unix)]
                    {
                        use tokio::signal::unix::{signal, SignalKind};
                        let mut sigterm = match signal(SignalKind::terminate()) {
                            Ok(s) => s,
                            Err(e) => {
                                warn!("[Signal] Failed to install SIGTERM handler: {}", e);
                                return;
                            }
                        };
                        let mut sigint = match signal(SignalKind::interrupt()) {
                            Ok(s) => s,
                            Err(e) => {
                                warn!("[Signal] Failed to install SIGINT handler: {}", e);
                                return;
                            }
                        };
                        tokio::select! {
                            _ = sigterm.recv() => info!("[Signal] SIGTERM — requesting exit"),
                            _ = sigint.recv() => info!("[Signal] SIGINT — requesting exit"),
                        }
                    }
                    #[cfg(windows)]
                    {
                        use tokio::signal::windows::{
                            ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown,
                        };
                        let (mut c_c, mut c_break, mut c_close, mut c_logoff, mut c_shutdown) =
                            match (
                                ctrl_c(),
                                ctrl_break(),
                                ctrl_close(),
                                ctrl_logoff(),
                                ctrl_shutdown(),
                            ) {
                                (Ok(a), Ok(b), Ok(c), Ok(d), Ok(e)) => (a, b, c, d, e),
                                _ => {
                                    warn!("[Signal] Failed to install console handlers");
                                    return;
                                }
                            };
                        tokio::select! {
                            _ = c_c.recv() => info!("[Signal] Ctrl+C — requesting exit"),
                            _ = c_break.recv() => info!("[Signal] Ctrl+Break — requesting exit"),
                            _ = c_close.recv() => info!("[Signal] Console close — requesting exit"),
                            _ = c_logoff.recv() => info!("[Signal] Logoff — requesting exit"),
                            _ = c_shutdown.recv() => info!("[Signal] Shutdown — requesting exit"),
                        }
                    }
                    app_handle.exit(0);
                });
            }

            info!("Application started successfully");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_version,
            get_bundle_version,
            // Space commands
            commands::list_spaces,
            commands::get_space,
            commands::create_space,
            commands::rename_space,
            commands::delete_space,
            commands::list_space_base_dirs,
            commands::add_space_base_dir,
            commands::remove_space_base_dir,
            commands::open_space_config_file,
            commands::read_space_config,
            commands::save_space_config,
            commands::remove_server_from_config,
            commands::refresh_tray_menu,
            // Server Discovery commands (v2)
            commands::discover_servers,
            commands::get_server_definition,
            commands::get_registry_ui_config,
            commands::get_registry_home_config,
            commands::is_registry_offline,
            commands::refresh_registry,
            commands::search_servers,
            // Private Library commands
            commands::get_private_server_usage,
            commands::save_private_server,
            commands::delete_private_server,
            commands::detach_server_to_space_config,
            commands::list_space_custom_servers,
            commands::import_space_custom_server,
            // Installed Server commands
            commands::install_server,
            commands::uninstall_server,
            commands::list_installed_servers,
            commands::set_server_enabled,
            commands::set_server_oauth_connected,
            commands::save_server_inputs,
            // Credential reuse commands (Issue #227)
            commands::find_prior_credential,
            commands::get_prior_credential_values,
            // Credential Profile commands
            commands::list_credential_profiles,
            commands::get_credential_profiles_for_server,
            commands::get_credential_profile,
            commands::create_credential_profile,
            commands::rename_credential_profile,
            commands::update_credential_profile,
            commands::delete_credential_profile,
            // FeatureSet commands
            commands::list_feature_sets,
            commands::list_feature_sets_by_space,
            commands::get_feature_set,
            commands::get_feature_set_with_members,
            commands::create_feature_set,
            commands::update_feature_set,
            commands::delete_feature_set,
            commands::add_feature_set_member,
            commands::remove_feature_set_member,
            commands::set_feature_set_members,
            commands::set_feature_set_auto_include,
            commands::get_starter_tool_summary,
            commands::get_starter_auto_include_default,
            commands::set_starter_auto_include_default,
            // Individual feature member commands
            commands::add_feature_to_set,
            commands::remove_feature_from_set,
            commands::get_feature_set_members,
            // Client custom feature sets
            // Server feature commands
            commands::list_server_features,
            commands::list_server_features_by_server,
            commands::list_server_features_by_type,
            commands::get_server_feature,
            commands::seed_server_features,
            // Client commands
            commands::list_clients,
            commands::get_client,
            commands::create_client,
            commands::delete_client,
            commands::init_preset_clients,
            // Workspace binding commands (resolver v2)
            commands::list_workspace_bindings,
            commands::list_workspace_bindings_for_space,
            commands::list_reported_workspace_roots,
            commands::clear_unmapped_reported_roots,
            commands::create_workspace_binding,
            commands::update_workspace_binding,
            commands::delete_workspace_binding,
            commands::validate_workspace_root,
            commands::get_workspace_effective_features,
            // Per-workspace MCP client config install (X-Mcpmux-Workspace header)
            commands::list_workspace_install_clients,
            commands::generate_workspace_config_snippet,
            commands::install_workspace_mcp_config,
            // Meta-tool approval (self-management mcpmux_* tools)
            commands::respond_to_meta_tool_approval,
            commands::list_meta_tool_grants,
            commands::revoke_meta_tool_grant,
            commands::get_meta_tools_require_approval,
            commands::set_meta_tools_require_approval,
            // Built-in servers (per-Space enablement + per-tool toggles)
            commands::list_builtin_servers,
            commands::set_builtin_server_enabled,
            commands::set_builtin_tool_enabled,
            // Config export commands
            commands::get_config_paths,
            commands::check_config_exists,
            commands::backup_existing_config,
            // Client install commands (one-click IDE setup)
            commands::add_to_vscode,
            commands::add_to_cursor,
            // Gateway commands
            commands::get_gateway_status,
            commands::get_gateway_port_settings,
            commands::set_gateway_port,
            commands::reset_gateway_port,
            commands::get_gateway_auth_disabled,
            commands::set_gateway_auth_disabled,
            commands::get_gateway_public_url_settings,
            commands::set_gateway_public_base_url,
            commands::reset_gateway_public_base_url,
            commands::get_gateway_network_access,
            commands::set_gateway_network_access,
            commands::probe_gateway_start,
            commands::take_pending_port_conflict,
            commands::start_gateway,
            commands::stop_gateway,
            commands::restart_gateway,
            // McpMux service (daemon) control
            commands::service_status,
            commands::service_start,
            commands::service_stop,
            commands::service_restart,
            commands::generate_gateway_config,
            commands::connect_server,
            commands::disconnect_server,
            commands::list_connected_servers,
            commands::connect_all_enabled_servers,
            commands::get_pool_stats,
            commands::refresh_oauth_tokens_on_startup,
            // OAuth commands
            commands::approve_oauth_consent,
            commands::get_pending_consent,
            commands::flush_pending_deep_link,
            commands::get_oauth_clients,
            commands::approve_oauth_client,
            commands::update_oauth_client,
            commands::delete_oauth_client,
            commands::register_api_key_client,
            commands::create_client_api_key,
            commands::list_client_api_keys,
            commands::revoke_client_api_key,
            commands::open_url,
            // Per-client grants for the rootless fallback path
            commands::get_oauth_client_grants,
            commands::grant_oauth_client_feature_set,
            commands::revoke_oauth_client_feature_set,
            // Server Manager commands (event-driven v2)
            commands::get_server_statuses,
            commands::enable_server_v2,
            commands::disable_server_v2,
            commands::start_auth_v2,
            commands::cancel_auth_v2,
            commands::retry_connection,
            commands::logout_server,
            commands::disconnect_server_v2,
            // Log commands
            commands::get_server_logs,
            commands::clear_server_logs,
            commands::get_server_log_file,
            commands::get_log_retention_days,
            commands::set_log_retention_days,
            // App log commands
            get_logs_path,
            open_logs_folder,
            // Startup settings commands
            commands::get_startup_settings,
            commands::update_startup_settings,
            commands::get_auto_install_updates,
            commands::set_auto_install_updates,
            commands::get_update_channel,
            commands::set_update_channel,
            commands::get_workspace_mapping_prompt_enabled,
            commands::set_workspace_mapping_prompt_enabled,
        ])
        .build(tauri::generate_context!())
        .expect("error while building McpMux application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::ExitRequested { .. } = event {
                // Graceful gateway shutdown on app exit. Without this, the
                // axum listener gets dropped without a close signal, and
                // Windows can leave the TCP socket bound in the kernel —
                // which is what orphan PID 21408 on :45818 was.
                //
                // We block for up to ~2.5s to let the listener close. Any
                // longer and Windows would kill us with a "process not
                // responding" dialog. Any shorter and we race with axum's
                // drain.
                if let Some(gw_state) =
                    app_handle.try_state::<Arc<RwLock<GatewayAppState>>>()
                {
                    let gw_state = gw_state.inner().clone();
                    tauri::async_runtime::block_on(async move {
                        let (handle, pool_service) = {
                            let mut state = gw_state.write().await;
                            state.running = false;
                            state.url = None;
                            state.bound_port = None;
                            (state.handle.take(), state.pool_service.take())
                        };
                        info!("[Gateway] ExitRequested — gracefully shutting down gateway");
                        mcpmux_runtime::shutdown_gateway_runtime(handle, pool_service).await;
                    });
                }
            }
        });
}

#[cfg(test)]
mod attach_env_tests {
    use super::names_control_endpoint;

    #[test]
    fn sockets_and_windows_pipes_name_the_endpoint() {
        assert!(names_control_endpoint("/run/user/1000/mcpmux/control.sock"));
        assert!(names_control_endpoint(r"\\.\pipe\mcpmux-0123456789abcdef"));
        assert!(names_control_endpoint(r"\\.\PIPE\mcpmux-0123456789abcdef"));
        assert!(names_control_endpoint("//./pipe/mcpmux-0123456789abcdef"));
        assert!(!names_control_endpoint("/home/me/.local/share/mcpmux"));
        assert!(!names_control_endpoint(
            r"C:\Users\me\AppData\Roaming\mcpmux"
        ));
    }
}
