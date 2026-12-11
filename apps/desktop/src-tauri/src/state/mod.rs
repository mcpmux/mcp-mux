//! Application state shared between Tauri commands.
//!
//! # Two backends
//!
//! The desktop can run in one of two modes:
//!
//! * **local** — the app owns the data directory: it holds the lock, opens
//!   the SQLite database and starts its own gateway. This is the default and
//!   the historical behaviour.
//! * **attached** — a `mcpmuxd` daemon already owns the data directory and
//!   the app drives it over the control protocol. The daemon stays the single
//!   writer, so both processes see the same data, the same gateway port and
//!   the same live state, and a change made in one shows up in the other.
//!
//! The mode is chosen by [`AppState::attach`] (or [`AppState::new`] for the
//! local one). The command layer does not branch on the mode: both modes
//! expose the same repository traits and the same services, only the
//! implementation behind them differs.
//!
//! The local backend wraps [`mcpmux_runtime::Runtime`], which owns the data
//! directory lock, the SQLite database, encryption, the repository graph,
//! discovery, the log manager, the event bus and the gateway bootstrap. The
//! remote backend replaces the repositories with socket-backed ones and keeps
//! the read-only caches (discovery, log manager) local, because they hold no
//! database state.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mcpmux_core::{
    AppSettingsRepository, CredentialProfileRepository, CredentialRepository, FeatureSetRepository,
    InboundMcpClientRepository, InstalledServerRepository, ServerFeatureRepository,
    SpaceBaseDirRepository, SpaceBuiltinConfigRepository, WorkspaceBindingRepository,
};
use mcpmux_runtime::Runtime;

/// Global application state accessible from commands.
pub struct AppState {
    /// Where the application state gets its data from.
    backend: Backend,

    /// Aliases for fields renamed by the runtime extraction. See the
    /// module-level docs for the full mapping.
    pub settings_repository: Arc<dyn AppSettingsRepository>,
    pub space_repository: Arc<dyn mcpmux_core::SpaceRepository>,
    pub installed_server_repository: Arc<dyn InstalledServerRepository>,
    pub credential_repository: Arc<dyn CredentialRepository>,
    pub credential_profile_repository: Arc<dyn CredentialProfileRepository>,
    pub feature_set_repository: Arc<dyn FeatureSetRepository>,
    pub client_repository: Arc<dyn InboundMcpClientRepository>,
    pub workspace_binding_repository: Arc<dyn WorkspaceBindingRepository>,
    pub space_base_dir_repository: Arc<dyn SpaceBaseDirRepository>,
    pub space_builtin_config_repository: Arc<dyn SpaceBuiltinConfigRepository>,
    pub server_feature_repository: Arc<dyn mcpmux_storage::ServerFeatureRepository>,
    pub server_feature_repository_core: Arc<dyn ServerFeatureRepository>,
    pub outbound_oauth_repository: Arc<dyn mcpmux_core::OutboundOAuthRepository>,
}

/// Where the application state gets its data from.
enum Backend {
    /// The app owns the data directory.
    Local(Arc<Runtime>),
    /// A daemon owns the data directory; the app drives it over the control
    /// protocol.
    Attached {
        /// The control client for the daemon.
        client: Arc<mcpmux_control_client::SharedControlClient>,
        /// The data directory the daemon owns. The app reads the user-space
        /// config files and the log files from it.
        data_dir: PathBuf,
        /// The Spaces configuration directory inside the data directory.
        spaces_dir: PathBuf,
        /// The services that do not need the database.
        services: LocalServices,
    },
}

/// The services that hold no database state.
///
/// They exist in both modes: in the local one they come from the runtime,
/// in the attached one they are built from the daemon's data directory.
struct LocalServices {
    space_service: Option<mcpmux_core::service::SpaceService>,
    gateway_port_service: Option<Arc<mcpmux_core::service::GatewayPortService>>,
    server_discovery: Option<Arc<mcpmux_core::service::ServerDiscoveryService>>,
    /// The daemon's log directory and a manager reading it. Attached, the
    /// daemon may move it (`--log-dir` on a restart): see
    /// [`AppState::follow_daemon_log_dir`].
    server_log_manager:
        Option<std::sync::RwLock<(PathBuf, Arc<mcpmux_core::service::ServerLogManager>)>>,
    event_bus: Option<mcpmux_core::SharedEventBus>,
}

impl AppState {
    /// Build the application state for the given data directory, owning it.
    ///
    /// Delegates to [`mcpmux_runtime::RuntimeBuilder`] for everything
    /// environment-neutral: lock acquisition, key provider, SQLite +
    /// migrations, repository graph, JWT secret, event bus.
    ///
    /// The setup closure runs synchronously; Tauri's `async_runtime`
    /// provides the Tokio context so the runtime's `build()` can use
    /// `block_in_place` internally.
    pub fn new(data_dir: PathBuf) -> anyhow::Result<Self> {
        let runtime = tauri::async_runtime::block_on(async {
            mcpmux_runtime::RuntimeBuilder::new()
                .with_data_dir(data_dir)
                // After an in-place update the OS relaunches the new build
                // before the old process has exited and released the lock;
                // wait it out the same way gateway auto-start waits for the
                // port instead of failing setup.
                .with_lock_wait(mcpmux_core::service::AUTOSTART_PORT_WAIT)
                .build()
                .await
        })?;

        Ok(Self {
            settings_repository: runtime.repositories.app_settings.clone(),
            space_repository: runtime.repositories.space.clone(),
            installed_server_repository: runtime.repositories.installed_server.clone(),
            credential_repository: runtime.repositories.credential.clone(),
            credential_profile_repository: runtime.repositories.credential_profile.clone(),
            feature_set_repository: runtime.repositories.feature_set.clone(),
            client_repository: runtime.repositories.client.clone(),
            workspace_binding_repository: runtime.repositories.workspace_binding.clone(),
            space_base_dir_repository: runtime.repositories.space_base_dir.clone(),
            space_builtin_config_repository: runtime.repositories.space_builtin_config.clone(),
            server_feature_repository: runtime.repositories.server_feature.clone(),
            server_feature_repository_core: runtime.repositories.server_feature_core.clone(),
            outbound_oauth_repository: runtime.repositories.backend_oauth.clone(),
            backend: Backend::Local(runtime),
        })
    }

    /// Attach to a running daemon instead of owning the data directory.
    ///
    /// `data_dir` and `socket` are resolved the same way the CLI resolves
    /// them: an explicit socket path wins, otherwise the socket is derived
    /// from the data directory.
    ///
    /// The repositories built here all talk to the daemon over the control
    /// protocol, so the daemon remains the only writer of the database.
    ///
    /// `status` is the daemon's answer to `status` when it was reachable at
    /// startup; it supplies the data and log directories the daemon really
    /// uses. In attached mode the app must also start while the daemon is
    /// stopped (so the UI can offer to start it), so it is optional.
    pub fn attach(
        data_dir: Option<&Path>,
        socket: Option<&Path>,
        status: Option<&mcpmux_control::DaemonStatus>,
    ) -> anyhow::Result<Self> {
        // The daemon's own spelling wins: it stored rows (UserConfig sources)
        // under it, and they are matched by exact path. A relative or
        // differently spelled MCPMUX_ATTACH value would miss them.
        // Not answering: spell it as the daemon will (`resolve_data_dir`, a
        // relative path made absolute, nothing else). The socket is named
        // after that spelling too, so a daemon later answering on it uses
        // the same one.
        let resolved_data_dir = match (data_dir, status) {
            (_, Some(status)) => PathBuf::from(&status.data_dir),
            (Some(dir), None) => mcpmux_runtime::resolve_data_dir(Some(dir))?,
            (None, None) => match std::env::var_os("MCPMUX_DATA_DIR") {
                Some(dir) => mcpmux_runtime::resolve_data_dir(Some(Path::new(&dir)))?,
                // Only a socket was named and the daemon is not answering. The
                // default data directory is right when its daemon would listen
                // on exactly that socket; otherwise it cannot be guessed.
                None => socket
                    .and_then(default_data_dir_for_socket)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "the McpMux daemon is not answering, so its data directory is \
                             unknown; set MCPMUX_DATA_DIR to it (or set MCPMUX_ATTACH to the \
                             data directory instead of the socket)"
                        )
                    })?,
            },
        };

        // Lazy connection: dials on first use. The app keeps running while the
        // daemon is stopped and reconnects once it is started again.
        let client = mcpmux_control_client::SharedControlClient::connect_lazy(
            Some(&resolved_data_dir),
            socket,
        )?;

        let remote = mcpmux_control_client::repositories::Remote::new(client.clone());

        let spaces_dir = resolved_data_dir.join("spaces");

        // The SpaceService and the settings service are plain wrappers over
        // the repositories, so they work over the socket unchanged.
        let space_repository: Arc<dyn mcpmux_core::SpaceRepository> = Arc::new(
            mcpmux_control_client::repositories::RemoteSpaceRepository::new(remote.clone()),
        );
        let settings_repository: Arc<dyn AppSettingsRepository> = Arc::new(
            mcpmux_control_client::repositories::RemoteAppSettingsRepository::new(remote.clone()),
        );

        // The read-only caches stay local: they hold no database state, and
        // the app reads the same registry and the same log files the daemon
        // writes. Discovery is wired the way the runtime wires it, so the
        // registry and its settings apply here too. The registry is the one
        // the daemon reports (its `--registry-url` may differ from this
        // app's environment); with no daemon answering at startup, it is
        // `MCPMUX_REGISTRY_URL` or the default, as the daemon's would be.
        let server_discovery = Arc::new(
            mcpmux_core::service::ServerDiscoveryService::new(
                resolved_data_dir.clone(),
                spaces_dir.clone(),
            )
            .with_registry_api(
                status
                    .and_then(|s| s.registry_url.clone())
                    .or_else(|| std::env::var("MCPMUX_REGISTRY_URL").ok())
                    .unwrap_or_else(|| mcpmux_runtime::DEFAULT_REGISTRY_URL.to_string()),
            )
            .with_settings_service(Arc::new(
                mcpmux_core::service::AppSettingsService::new(settings_repository.clone()),
            )),
        );
        // The daemon may log elsewhere (`--log-dir`); it says where.
        let logs_dir = status
            .and_then(|s| s.log_dir.as_deref())
            .map(PathBuf::from)
            .unwrap_or_else(|| resolved_data_dir.join("logs"));
        let server_log_manager = std::sync::RwLock::new((
            logs_dir.clone(),
            Arc::new(mcpmux_core::service::ServerLogManager::new(
                mcpmux_core::domain::LogConfig {
                    base_dir: logs_dir,
                    ..Default::default()
                },
            )),
        ));

        let space_service = mcpmux_core::service::SpaceService::new(space_repository.clone());
        let gateway_port_service = Arc::new(mcpmux_core::service::GatewayPortService::new(
            settings_repository.clone(),
        ));
        let event_bus = mcpmux_core::create_shared_event_bus();

        Ok(Self {
            settings_repository: settings_repository.clone(),
            space_repository: space_repository.clone(),
            installed_server_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteInstalledServerRepository::new(
                    remote.clone(),
                ),
            ),
            credential_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteCredentialRepository::new(
                    remote.clone(),
                ),
            ),
            credential_profile_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteCredentialProfileRepository::new(
                    remote.clone(),
                ),
            ),
            feature_set_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteFeatureSetRepository::new(
                    remote.clone(),
                ),
            ),
            client_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteInboundMcpClientRepository::new(
                    remote.clone(),
                ),
            ),
            workspace_binding_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteWorkspaceBindingRepository::new(
                    remote.clone(),
                ),
            ),
            space_base_dir_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteSpaceBaseDirRepository::new(
                    remote.clone(),
                ),
            ),
            space_builtin_config_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteSpaceBuiltinConfigRepository::new(
                    remote.clone(),
                ),
            ),
            server_feature_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteStorageServerFeatureRepository::new(
                    remote.clone(),
                ),
            ),
            server_feature_repository_core: Arc::new(
                mcpmux_control_client::repositories::RemoteServerFeatureRepository::new(
                    remote.clone(),
                ),
            ),
            outbound_oauth_repository: Arc::new(
                mcpmux_control_client::repositories::RemoteOutboundOAuthRepository::new(
                    remote.clone(),
                ),
            ),
            backend: Backend::Attached {
                client,
                data_dir: resolved_data_dir,
                spaces_dir,
                services: LocalServices {
                    space_service: Some(space_service),
                    gateway_port_service: Some(gateway_port_service),
                    server_discovery: Some(server_discovery),
                    server_log_manager: Some(server_log_manager),
                    event_bus: Some(event_bus),
                },
            },
        })
    }

    /// Whether the app is attached to a running daemon.
    pub fn is_attached(&self) -> bool {
        matches!(self.backend, Backend::Attached { .. })
    }

    /// The control client of the attached daemon, when attached.
    pub fn control_client(&self) -> Option<&Arc<mcpmux_control_client::SharedControlClient>> {
        match &self.backend {
            Backend::Attached { client, .. } => Some(client),
            Backend::Local(_) => None,
        }
    }

    /// Data directory root. Kept as a method (returning `&Path`) so
    /// callers that did `app_state.data_dir().to_path_buf()` keep working.
    pub fn data_dir(&self) -> &Path {
        match &self.backend {
            Backend::Local(runtime) => &runtime.data_dir,
            Backend::Attached { data_dir, .. } => data_dir,
        }
    }

    /// Spaces configuration directory. Same rationale as [`Self::data_dir`].
    #[allow(dead_code)]
    pub fn spaces_dir(&self) -> &Path {
        match &self.backend {
            Backend::Local(runtime) => &runtime.spaces_dir,
            Backend::Attached { spaces_dir, .. } => spaces_dir,
        }
    }

    /// Get the path to a specific space's config file.
    ///
    /// Fails when `space_id` is not a valid UUID — the id arrives over
    /// IPC, so this is the path-traversal guard for every space-config
    /// command.
    pub fn space_config_path(&self, space_id: &str) -> Result<PathBuf, String> {
        mcpmux_core::get_space_config_path(self.spaces_dir(), space_id)
            .map_err(|e| format!("Invalid space id '{space_id}': {e}"))
    }

    /// Access the underlying runtime for the few callers that need it
    /// (gateway construction in `commands/gateway.rs`, event-bridge
    /// subscribers in Phase 2).
    ///
    /// Returns `None` in the attached mode: there is no runtime, because
    /// there is no database and no lock.
    pub fn runtime(&self) -> Option<&Arc<Runtime>> {
        match &self.backend {
            Backend::Local(runtime) => Some(runtime),
            Backend::Attached { .. } => None,
        }
    }

    /// The Space service.
    pub fn space_service(&self) -> &mcpmux_core::service::SpaceService {
        match &self.backend {
            Backend::Local(runtime) => &runtime.space_service,
            Backend::Attached { services, .. } => services
                .space_service
                .as_ref()
                .expect("the attached backend always builds a SpaceService"),
        }
    }

    /// The gateway port service.
    pub fn gateway_port_service(&self) -> Arc<mcpmux_core::service::GatewayPortService> {
        match &self.backend {
            Backend::Local(runtime) => runtime.gateway_port_service.clone(),
            Backend::Attached { services, .. } => services
                .gateway_port_service
                .clone()
                .expect("the attached backend always builds a GatewayPortService"),
        }
    }

    /// The server discovery service.
    pub fn server_discovery(&self) -> Arc<mcpmux_core::service::ServerDiscoveryService> {
        match &self.backend {
            Backend::Local(runtime) => runtime.server_discovery.clone(),
            Backend::Attached { services, .. } => services
                .server_discovery
                .clone()
                .expect("the attached backend always builds a ServerDiscoveryService"),
        }
    }

    /// The server log manager.
    pub fn server_log_manager(&self) -> Arc<mcpmux_core::service::ServerLogManager> {
        match &self.backend {
            Backend::Local(runtime) => runtime.server_log_manager.clone(),
            Backend::Attached { services, .. } => services
                .server_log_manager
                .as_ref()
                .expect("the attached backend always builds a ServerLogManager")
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .1
                .clone(),
        }
    }

    /// Attached: read server logs from where the daemon says it writes them
    /// now. A daemon that was not answering at attach time, or restarted
    /// with another `--log-dir`, reports it in `status`.
    pub fn follow_daemon_log_dir(&self, log_dir: Option<&str>) {
        let (Backend::Attached { services, .. }, Some(dir)) = (&self.backend, log_dir) else {
            return;
        };
        let Some(lock) = services.server_log_manager.as_ref() else {
            return;
        };
        let dir = PathBuf::from(dir);
        let mut current = lock.write().unwrap_or_else(|e| e.into_inner());
        if current.0 != dir {
            tracing::info!(log_dir = %dir.display(), "[State] following the daemon's log directory");
            let manager = Arc::new(mcpmux_core::service::ServerLogManager::new(
                mcpmux_core::domain::LogConfig {
                    base_dir: dir.clone(),
                    ..Default::default()
                },
            ));
            *current = (dir, manager.clone());
            // The daemon applies no retention itself: clean the directory now
            // rather than at the next daily run.
            let settings = mcpmux_core::AppSettingsService::new(self.settings_repository.clone());
            tauri::async_runtime::spawn(async move {
                let days = settings.get_log_retention_days().await;
                if days > 0 {
                    if let Err(e) = manager.cleanup_logs_older_than(days).await {
                        tracing::warn!(error = %e, "[LogCleanup] cleanup of the daemon's logs failed");
                    }
                }
            });
        }
    }

    /// The shared event bus.
    pub fn event_bus(&self) -> mcpmux_core::SharedEventBus {
        match &self.backend {
            Backend::Local(runtime) => runtime.event_bus.clone(),
            Backend::Attached { services, .. } => services
                .event_bus
                .clone()
                .expect("the attached backend always builds an event bus"),
        }
    }
}

/// The default data directory, when the daemon using it would listen on
/// `socket`.
fn default_data_dir_for_socket(socket: &Path) -> Option<PathBuf> {
    let dir = mcpmux_runtime::resolve_data_dir(None).ok()?;
    let derived = mcpmux_control_client::resolve_socket_path(Some(&dir), None).ok()?;
    let named = mcpmux_control_client::resolve_socket_path(None, Some(socket)).ok()?;
    crate::commands::service::same_endpoint(&derived, &named).then_some(dir)
}
