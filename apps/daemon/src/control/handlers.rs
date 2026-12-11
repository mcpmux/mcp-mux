//! Control-socket request handling.
//!
//! Every handler runs against the live daemon: mutations go through the same
//! repositories and application services the gateway uses, emit domain events,
//! and refresh in-memory gateway state where relevant. Nothing here writes the
//! SQLite database behind the daemon's back.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use mcpmux_control::REDACTED_SECRET;
use mcpmux_control::{
    codes, AuthUrlResponse, BaseDirsAddParams, BaseDirsListParams, BaseDirsRemoveParams,
    BuiltinConfigGetParams, BuiltinConfigSetServerParams, BuiltinConfigSetToolParams,
    ClientsCreateParams, ClientsDeleteParams, ClientsListParams, ConfigExportParams,
    ConfigExportResponse, ConfigExportSpaceParams, ConfigExportSpaceResponse, ConfigImportParams,
    ConfigImportResponse, ConfigValidateParams, ConfigValidateResponse,
    CredentialProfilesDeleteParams, CredentialProfilesGetParams, CredentialProfilesListParams,
    CredentialProfilesRenameParams, CredentialProfilesSaveParams,
    CredentialProfilesUsageCountParams, CredentialWire, CredentialWireList,
    CredentialsClearTokensParams, CredentialsDeleteAllParams, CredentialsDeleteParams,
    CredentialsGetParams, CredentialsListParams, CredentialsSaveParams, DaemonStatus,
    FeatureSetsAddMemberParams, FeatureSetsCreateParams, FeatureSetsDeleteParams,
    FeatureSetsGetParams, FeatureSetsListParams, FeatureSetsRemoveMemberParams,
    FeatureSetsSaveParams, FeatureSetsUpdateParams, InstalledServerRef, LegacyClientsDeleteParams,
    LegacyClientsSaveParams, LibraryDeleteParams, LibrarySaveParams, LogsClearParams,
    LogsListParams, Method, OutboundOauthDeleteParams, OutboundOauthGetParams,
    OutboundOauthListParams, OutboundOauthSaveParams, OutboundOauthWire, PortResponse,
    PortSetParams, RegistryListParams, RegistrySearchParams, RequestEnvelope,
    ServerFeaturesDeleteParams, ServerFeaturesUpsertParams, ServersAddParams,
    ServersAuthenticateParams, ServersConfigureParams, ServersCreateParams,
    ServersDisconnectParams, ServersFeaturesParams, ServersGetFeatureParams, ServersGetParams,
    ServersInspectParams, ServersListFullParams, ServersListParams, ServersRemoveParams,
    ServersSaveParams, ServersStatusParams, ServersTargetParams, SettingsDeleteParams,
    SettingsGetParams, SettingsListParams, SettingsSetParams, SpacesCreateParams,
    SpacesDeleteParams, SpacesGetParams, SpacesSetDefaultParams, SpacesUpdateParams,
    WorkspaceConfigParams, WorkspaceConfigResponse, WorkspacesBindParams, WorkspacesListParams,
    WorkspacesUnbindParams,
};
use mcpmux_core::{
    ConfigExporter, ConfigFormat, Credential, CredentialType, DomainEvent, EventSender,
    FeatureType, LogLevel, MemberMode, PermissionAppService, ResolvedServer, ResolvedTransport,
    ServerAppService, ServerDefinition, TransportConfig, WorkspaceBinding,
};
use mcpmux_gateway::pool::transport::resolution::{
    combine_profile_inputs, missing_required_inputs, resolve_linked_profile,
    resolve_transport_config,
};
use mcpmux_gateway::{
    ConnectionContext, ConnectionResult, ConnectionStatus, FeatureService, GatewayState,
    PoolService, ServerKey, ServerManager,
};
use mcpmux_runtime::Runtime;
use mcpmux_storage::{InboundClient, InboundClientRepository, RegistrationType};
use serde::de::DeserializeOwned;
use serde_json::json;
use tracing::warn;
use uuid::Uuid;

/// Error with a stable wire code.
#[derive(Debug)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: codes::NOT_FOUND,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: codes::INVALID_PARAMS,
            message: message.into(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            code: codes::CONFLICT,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: codes::INTERNAL,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::internal(error.to_string())
    }
}

/// Everything a handler needs from the running daemon.
pub struct ControlState {
    pub runtime: Arc<Runtime>,
    /// The live gateway's state (auth mode, sessions).
    pub gateway_state: Arc<tokio::sync::RwLock<GatewayState>>,
    /// Sender for the gateway's domain-event channel. Every mutation emits
    /// here so connected MCP sessions see `list_changed`; the event bridge
    /// then forwards each event once to `events.subscribe` listeners.
    pub gateway_events: EventSender,
    pub pool_service: Arc<PoolService>,
    pub feature_service: Arc<FeatureService>,
    pub server_manager: Arc<ServerManager>,
    pub pid: u32,
    pub version: &'static str,
    /// Locally bound gateway origin, e.g. `http://127.0.0.1:45818`.
    pub gateway_origin: String,
    pub port: u16,
    /// The port was given with `--port`, which wins over the setting.
    pub port_pinned: bool,
    /// Credential-profile changes still to apply to running servers.
    pub profile_changes: ProfileChangeQueue,
}

/// Applies credential-profile changes to the servers that use them, one
/// change at a time and in the order they were made.
///
/// Reconnecting the linked servers one after another can take minutes (cold
/// `npx` starts), longer than a client waits for an answer, so the request
/// answers once the profile is stored and this worker does the rest.
#[derive(Default)]
pub struct ProfileChangeQueue {
    sender:
        std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<Vec<mcpmux_core::InstalledServer>>>,
}

impl ProfileChangeQueue {
    fn push(&self, state: &Arc<ControlState>, servers: Vec<mcpmux_core::InstalledServer>) {
        if servers.is_empty() {
            return;
        }
        let sender = self.sender.get_or_init(|| {
            let (sender, mut receiver) =
                tokio::sync::mpsc::unbounded_channel::<Vec<mcpmux_core::InstalledServer>>();
            // A weak handle: the worker must not keep the daemon's state alive
            // after shutdown.
            let state = Arc::downgrade(state);
            tokio::spawn(async move {
                while let Some(servers) = receiver.recv().await {
                    let Some(state) = state.upgrade() else {
                        return;
                    };
                    for installed in servers {
                        // Each change in its own task: a panic in one fails
                        // that server's reconnect, not the queue, so later
                        // changes still apply.
                        let task_state = state.clone();
                        let server_id = installed.server_id.clone();
                        let applied = tokio::spawn(async move {
                            apply_profile_change(&task_state, &installed).await;
                        })
                        .await;
                        if let Err(e) = applied {
                            tracing::error!(
                                server_id = %server_id,
                                error = %e,
                                "credential-profile change failed to apply"
                            );
                        }
                    }
                }
            });
            sender
        });
        if sender.send(servers).is_err() {
            tracing::error!("the credential-profile queue has stopped; running servers keep their old values until restarted");
        }
    }
}

impl ControlState {
    fn server_app_service(&self) -> ServerAppService {
        ServerAppService::new(
            self.runtime.repositories.installed_server.clone(),
            Some(self.runtime.repositories.server_feature_core.clone()),
            Some(self.runtime.repositories.credential.clone()),
            self.gateway_events.clone(),
        )
        .with_credential_profile_repo(self.runtime.repositories.credential_profile.clone())
        .with_outbound_oauth_repo(self.runtime.repositories.backend_oauth.clone())
    }

    fn permission_app_service(&self) -> PermissionAppService {
        PermissionAppService::new(
            self.runtime.repositories.feature_set.clone(),
            self.gateway_events.clone(),
        )
    }

    /// The unified inbound-client repository (storage). The gateway validates
    /// API keys against this repository's `inbound_client_api_keys` table, so
    /// CLI-registered clients MUST be created here — not through the legacy
    /// `ClientAppService`, whose `access_key` the gateway never checks.
    fn inbound_client_repo(&self) -> InboundClientRepository {
        InboundClientRepository::new(self.runtime.database.clone())
    }

    /// Emit on the gateway's channel (not the runtime bus) so MCPNotifier
    /// reacts; see [`Self::gateway_events`].
    fn emit(&self, event: DomainEvent) {
        self.gateway_events.emit(event);
    }
}

fn params<T: DeserializeOwned>(request: &RequestEnvelope) -> Result<T, ApiError> {
    let value = if request.params.is_null() {
        serde_json::json!({})
    } else {
        request.params.clone()
    };
    serde_json::from_value(value).map_err(|e| ApiError::invalid(e.to_string()))
}

/// Resolve the target Space: an explicit id (validated to exist) or the
/// daemon's default Space.
async fn resolve_space(state: &ControlState, space_id: Option<&str>) -> Result<Uuid, ApiError> {
    match space_id {
        Some(raw) => {
            let id =
                Uuid::parse_str(raw).map_err(|e| ApiError::invalid(format!("space_id: {e}")))?;
            match state.runtime.repositories.space.get(&id).await? {
                Some(_) => Ok(id),
                None => Err(ApiError::not_found(format!("space {raw} not found"))),
            }
        }
        None => state
            .runtime
            .repositories
            .space
            .get_default()
            .await?
            .map(|space| space.id)
            .ok_or_else(|| ApiError::not_found("no default space")),
    }
}

/// The Space a FeatureSet's members live in: its own `space_id`. An explicit
/// `--space` must agree with it; only a FeatureSet without a Space falls back
/// to `--space` / the default Space.
async fn feature_set_space(
    state: &ControlState,
    feature_set: &mcpmux_core::FeatureSet,
    requested: Option<&str>,
) -> Result<Uuid, ApiError> {
    let Some(own) = feature_set.space_id.as_deref() else {
        return resolve_space(state, requested).await;
    };
    let own = Uuid::parse_str(own).map_err(|e| {
        ApiError::internal(format!(
            "feature set {} has a bad space id: {e}",
            feature_set.id
        ))
    })?;
    if let Some(raw) = requested {
        let requested =
            Uuid::parse_str(raw).map_err(|e| ApiError::invalid(format!("space_id: {e}")))?;
        if requested != own {
            return Err(ApiError::invalid(format!(
                "feature set {} belongs to space {own}, not {requested}",
                feature_set.id
            )));
        }
    }
    Ok(own)
}

async fn find_installed(
    state: &ControlState,
    space: Uuid,
    server_id: &str,
) -> Result<mcpmux_core::InstalledServer, ApiError> {
    state
        .runtime
        .repositories
        .installed_server
        .get_by_server_id(&space.to_string(), server_id)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "server {server_id} is not installed in space {space}"
            ))
        })
}

/// Dispatch one request to its handler. `events.subscribe` is special-cased by
/// the connection loop and never reaches here.
pub async fn dispatch(
    state: &Arc<ControlState>,
    request: &RequestEnvelope,
) -> Result<serde_json::Value, ApiError> {
    let method = Method::parse(&request.method).ok_or_else(|| ApiError {
        code: codes::UNKNOWN_METHOD,
        message: format!("unknown method '{}'", request.method),
    })?;

    match method {
        Method::Ping => Ok(json!({"pong": true})),
        Method::Status => status(state).await,
        Method::Health => health(state).await,
        Method::Doctor => doctor(state).await,
        Method::SpacesList => spaces_list(state).await,
        Method::SpacesGet => spaces_get(state, params(request)?).await,
        Method::SpacesCreate => spaces_create(state, params(request)?).await,
        Method::SpacesDelete => spaces_delete(state, params(request)?).await,
        Method::SpacesSetDefault => spaces_set_default(state, params(request)?).await,
        Method::SpacesUpdate => spaces_update(state, params(request)?).await,
        Method::BaseDirsList => base_dirs_list(state, params(request)?).await,
        Method::BaseDirsAdd => base_dirs_add(state, params(request)?).await,
        Method::BaseDirsRemove => base_dirs_remove(state, params(request)?).await,
        Method::FeatureSetsList => feature_sets_list(state, params(request)?).await,
        Method::FeatureSetsGet => feature_sets_get(state, params(request)?).await,
        Method::FeatureSetsCreate => feature_sets_create(state, params(request)?).await,
        Method::FeatureSetsUpdate => feature_sets_update(state, params(request)?).await,
        Method::FeatureSetsDelete => feature_sets_delete(state, params(request)?).await,
        Method::FeatureSetsAddMember => feature_sets_add_member(state, params(request)?).await,
        Method::FeatureSetsRemoveMember => {
            feature_sets_remove_member(state, params(request)?).await
        }
        Method::ServersList => servers_list(state, params(request)?).await,
        Method::ServersListFull => servers_list_full(state, params(request)?).await,
        Method::ServersGet => servers_get(state, params(request)?).await,
        Method::ServersInspect => servers_inspect(state, params(request)?).await,
        Method::ServersFeatures => servers_features(state, params(request)?).await,
        Method::RegistryList => registry_list(state, params(request)?).await,
        Method::RegistrySearch => registry_search(state, params(request)?).await,
        Method::LibraryList => library_list(state).await,
        Method::LibrarySave => library_save(state, params(request)?).await,
        Method::LibraryDelete => library_delete(state, params(request)?).await,
        Method::ServersAdd => servers_add(state, params(request)?).await,
        Method::ServersCreate => servers_create(state, params(request)?).await,
        Method::ServersConfigure => servers_configure(state, params(request)?).await,
        Method::ServersEnable => servers_enable(state, params(request)?).await,
        Method::ServersDisable => servers_disable(state, params(request)?).await,
        Method::ServersRemove => servers_remove(state, params(request)?).await,
        Method::ServersSave => servers_save(state, params(request)?).await,
        Method::ServersAuthenticate => servers_authenticate(state, params(request)?).await,
        Method::WorkspacesList => workspaces_list(state, params(request)?).await,
        Method::WorkspacesBind => workspaces_bind(state, params(request)?).await,
        Method::WorkspacesUnbind => workspaces_unbind(state, params(request)?).await,
        Method::ClientsList => clients_list(state, params(request)?).await,
        Method::ClientsCreate => clients_create(state, params(request)?).await,
        Method::ClientsDelete => clients_delete(state, params(request)?).await,
        Method::LogsList => logs_list(state, params(request)?).await,
        Method::LogsClear => logs_clear(state, params(request)?).await,
        Method::ConfigExport => config_export(state, params(request)?).await,
        Method::ConfigExportSpace => config_export_space(state, params(request)?).await,
        Method::ConfigImport => config_import(state, params(request)?).await,
        Method::ConfigValidate => config_validate(params(request)?).await,
        Method::WorkspaceConfig => workspace_config(state, params(request)?).await,
        Method::PortGet => port_get(state).await,
        Method::PortSet => port_set(state, params(request)?).await,
        Method::PortClear => port_clear(state).await,
        Method::SettingsGet => settings_get(state, params(request)?).await,
        Method::SettingsSet => settings_set(state, params(request)?).await,
        Method::SettingsDelete => settings_delete(state, params(request)?).await,
        Method::SettingsList => settings_list(state, params(request)?).await,
        Method::CredentialsList => credentials_list(state, params(request)?).await,
        Method::CredentialsGet => credentials_get(state, params(request)?).await,
        Method::CredentialsSave => credentials_save(state, params(request)?).await,
        Method::CredentialsDelete => credentials_delete(state, params(request)?).await,
        Method::CredentialsDeleteAll => credentials_delete_all(state, params(request)?).await,
        Method::CredentialsClearTokens => credentials_clear_tokens(state, params(request)?).await,
        Method::CredentialProfilesList => credential_profiles_list(state, params(request)?).await,
        Method::CredentialProfilesGet => credential_profiles_get(state, params(request)?).await,
        Method::CredentialProfilesSave => credential_profiles_save(state, params(request)?).await,
        Method::CredentialProfilesRename => {
            credential_profiles_rename(state, params(request)?).await
        }
        Method::CredentialProfilesDelete => {
            credential_profiles_delete(state, params(request)?).await
        }
        Method::CredentialProfilesUsageCount => {
            credential_profiles_usage_count(state, params(request)?).await
        }
        Method::BuiltinConfigGet => builtin_config_get(state, params(request)?).await,
        Method::BuiltinConfigSetServer => builtin_config_set_server(state, params(request)?).await,
        Method::BuiltinConfigSetTool => builtin_config_set_tool(state, params(request)?).await,
        Method::ServerFeaturesUpsert => server_features_upsert(state, params(request)?).await,
        Method::ServerFeaturesDelete => server_features_delete(state, params(request)?).await,
        Method::ServersGetFeature => servers_get_feature(state, params(request)?).await,
        Method::ServersStatus => servers_status(state, params(request)?).await,
        Method::ServersDisconnect => servers_disconnect(state, params(request)?).await,
        Method::ServersCancelAuth => servers_cancel_auth(state, params(request)?).await,
        Method::ServersLogout => servers_logout(state, params(request)?).await,
        Method::OutboundOauthList => outbound_oauth_list(state, params(request)?).await,
        Method::OutboundOauthGet => outbound_oauth_get(state, params(request)?).await,
        Method::OutboundOauthSave => outbound_oauth_save(state, params(request)?).await,
        Method::OutboundOauthDelete => outbound_oauth_delete(state, params(request)?).await,
        Method::FeatureSetsSave => feature_sets_save(state, params(request)?).await,
        Method::LegacyClientsList => legacy_clients_list(state).await,
        Method::LegacyClientsSave => legacy_clients_save(state, params(request)?).await,
        Method::LegacyClientsDelete => legacy_clients_delete(state, params(request)?).await,
        Method::EventsSubscribe => Err(ApiError::internal(
            "events.subscribe must be handled by the connection loop",
        )),
    }
}

// =============================================================================
// Status / health
// =============================================================================

async fn status(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    let installed = state.runtime.repositories.installed_server.list().await?;
    let enabled = installed.iter().filter(|s| s.enabled).count();
    let connected = state.server_manager.connected_count().await;
    // Report what the running gateway enforces, not a settings row.
    let (auth_disabled, public_base_url) = {
        let gateway = state.gateway_state.read().await;
        (gateway.auth_disabled(), gateway.public_base_url.clone())
    };

    let status = DaemonStatus {
        pid: state.pid,
        version: state.version.to_string(),
        data_dir: state.runtime.data_dir.to_string_lossy().to_string(),
        gateway_url: state.gateway_origin.clone(),
        port: state.port,
        auth_disabled,
        connected_servers: connected,
        enabled_servers: enabled,
        log_dir: Some(state.runtime.logs_dir.to_string_lossy().to_string()),
        attach_api: mcpmux_control::ATTACH_API_VERSION,
        public_base_url,
        port_pinned: state.port_pinned,
        registry_url: Some(state.runtime.config.registry_url.clone()),
    };
    Ok(serde_json::to_value(status).expect("DaemonStatus is serializable"))
}

async fn health(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    Ok(json!({
        "status": "ok",
        "version": state.version,
        "pid": state.pid,
    }))
}

// =============================================================================
// Doctor
// =============================================================================

/// Diagnose the running daemon's deployment: data dir, key material, database,
/// listener, registry reachability, and whether configured stdio server
/// executables resolve on this host.
async fn doctor(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    use mcpmux_control::{CheckStatus, DoctorCheck, DoctorReport};

    let mut checks: Vec<DoctorCheck> = Vec::new();

    // Data directory.
    checks.push(if state.runtime.data_dir.is_dir() {
        DoctorCheck {
            id: "data_dir".into(),
            status: CheckStatus::Ok,
            message: format!(
                "data directory present: {}",
                state.runtime.data_dir.display()
            ),
            hint: None,
        }
    } else {
        DoctorCheck {
            id: "data_dir".into(),
            status: CheckStatus::Fail,
            message: format!(
                "data directory missing: {}",
                state.runtime.data_dir.display()
            ),
            hint: Some("re-run mcpmuxd with a valid --data-dir".into()),
        }
    });

    // Exclusive lock is held by this process for as long as it runs.
    checks.push(DoctorCheck {
        id: "data_dir_lock".into(),
        status: CheckStatus::Ok,
        message: format!(
            "exclusive lock held at {}",
            state.runtime.lock.path().display()
        ),
        hint: None,
    });

    // Key material: file provider only — check permissions where applicable.
    checks.push(check_key_files(&state.runtime.keys_dir));

    // Who can read the data and logs.
    checks.push(check_private_paths(
        &state.runtime.data_dir,
        &state.runtime.logs_dir,
        &state.runtime.db_path,
    ));

    // Database.
    checks.push(if state.runtime.db_path.is_file() {
        DoctorCheck {
            id: "database".into(),
            status: CheckStatus::Ok,
            message: format!("database present: {}", state.runtime.db_path.display()),
            hint: None,
        }
    } else {
        DoctorCheck {
            id: "database".into(),
            status: CheckStatus::Fail,
            message: format!("database missing: {}", state.runtime.db_path.display()),
            hint: Some("the daemon creates it on first start; check data-dir permissions".into()),
        }
    });

    // Which master key the stored data is encrypted with.
    checks.push(check_master_key_source(
        state.runtime.master_key_source,
        &state.runtime.keys_dir,
    ));

    // Listener: the gateway is up by the time the control socket exists.
    checks.push(DoctorCheck {
        id: "gateway_listener".into(),
        status: CheckStatus::Ok,
        message: format!("gateway listening on {}", state.gateway_origin),
        hint: None,
    });

    // Registry reachability (best-effort, no network failure is fatal).
    let offline = state.runtime.server_discovery.is_offline().await;
    checks.push(DoctorCheck {
        id: "registry".into(),
        status: if offline {
            CheckStatus::Warn
        } else {
            CheckStatus::Ok
        },
        message: if offline {
            "registry unreachable; using cached definitions".to_string()
        } else {
            "registry reachable".to_string()
        },
        hint: if offline {
            Some("check network access or --registry-url; cached servers still work".into())
        } else {
            None
        },
    });

    // Configured stdio servers: does each command resolve on PATH?
    let installed = state.runtime.repositories.installed_server.list().await?;
    let mut missing: Vec<String> = Vec::new();
    let mut checked = 0usize;
    for server in &installed {
        if let Some(definition) = server.get_definition() {
            if let mcpmux_core::TransportConfig::Stdio { command, .. } = &definition.transport {
                checked += 1;
                if !command_resolves(command) {
                    missing.push(format!("{} ({command})", server.server_id));
                }
            }
        }
    }
    checks.push(if missing.is_empty() {
        DoctorCheck {
            id: "server_executables".into(),
            status: CheckStatus::Ok,
            message: format!("{checked} stdio server command(s) resolve on PATH"),
            hint: None,
        }
    } else {
        DoctorCheck {
            id: "server_executables".into(),
            status: CheckStatus::Fail,
            message: format!("unresolved server command(s): {}", missing.join(", ")),
            hint: Some(
                "install the missing runtime (npx/uvx/docker) or set PATH for the service".into(),
            ),
        }
    });

    let healthy = !checks.iter().any(|c| c.status == CheckStatus::Fail);
    let report = DoctorReport { checks, healthy };
    Ok(serde_json::to_value(report).expect("DoctorReport is serializable"))
}

/// `text` single-quoted for a POSIX shell.
#[cfg(unix)]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The data directory holds the database (encrypted secrets plus everything
/// else), Space configs and possibly keys; the logs directory holds server
/// output. Both should be owned by the daemon's user and closed to others,
/// which also protects every file inside whatever its own mode.
fn check_private_paths(
    data_dir: &std::path::Path,
    logs_dir: &std::path::Path,
    db_path: &std::path::Path,
) -> mcpmux_control::DoctorCheck {
    use mcpmux_control::{CheckStatus, DoctorCheck};

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let mut foreign = Vec::new();
        let mut open: Vec<(std::path::PathBuf, u32)> = Vec::new();
        let mut unreadable = Vec::new();
        let canonical = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or(p.to_path_buf());
        let mut dirs = vec![data_dir];
        if !canonical(logs_dir).starts_with(canonical(data_dir)) {
            dirs.push(logs_dir);
        }
        for dir in dirs {
            let meta = match std::fs::metadata(dir) {
                Ok(meta) => meta,
                Err(e) => {
                    unreadable.push(format!("{} ({e})", dir.display()));
                    continue;
                }
            };
            let mode = meta.permissions().mode() & 0o777;
            if meta.uid() != euid {
                foreign.push(format!("{} (uid {})", dir.display(), meta.uid()));
            } else if mode & 0o077 != 0 {
                open.push((dir.to_path_buf(), mode));
            }
        }
        let db_mode = std::fs::metadata(db_path)
            .map(|m| format!("{:o}", m.permissions().mode() & 0o777))
            .unwrap_or_else(|_| "missing".into());
        if !foreign.is_empty() {
            DoctorCheck {
                id: "file_permissions".into(),
                status: CheckStatus::Fail,
                message: format!("owned by another user: {}", foreign.join(", ")),
                hint: Some("run the daemon as the owner, or give it its own --data-dir".into()),
            }
        } else if !open.is_empty() {
            let listed: Vec<String> = open
                .iter()
                .map(|(dir, mode)| format!("{} is {mode:o}", dir.display()))
                .collect();
            DoctorCheck {
                id: "file_permissions".into(),
                status: CheckStatus::Warn,
                message: format!(
                    "readable by other users: {} (database {db_mode})",
                    listed.join(", ")
                ),
                hint: Some(format!(
                    "run: chmod 700 {}",
                    open.iter()
                        .map(|(dir, _)| shell_quote(&dir.to_string_lossy()))
                        .collect::<Vec<_>>()
                        .join(" ")
                )),
            }
        } else if !unreadable.is_empty() {
            DoctorCheck {
                id: "file_permissions".into(),
                status: CheckStatus::Warn,
                message: format!("cannot check: {}", unreadable.join(", ")),
                hint: None,
            }
        } else {
            DoctorCheck {
                id: "file_permissions".into(),
                status: CheckStatus::Ok,
                message: format!("data and log directories are owner-only (database {db_mode})"),
                hint: None,
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = (data_dir, logs_dir, db_path);
        DoctorCheck {
            id: "file_permissions".into(),
            status: CheckStatus::Skip,
            message: "permission audit is Unix-only (Windows uses the profile ACLs)".into(),
            hint: None,
        }
    }
}

/// Inspect the key directory and any key files present. A `file` provider that
/// has not created keys yet is `Skip`, not a failure.
fn check_key_files(keys_dir: &std::path::Path) -> mcpmux_control::DoctorCheck {
    use mcpmux_control::{CheckStatus, DoctorCheck};

    if !keys_dir.is_dir() {
        return DoctorCheck {
            id: "key_files".into(),
            status: CheckStatus::Skip,
            message: "no file-backed keys (OS keychain/DPAPI provider in use)".into(),
            hint: None,
        };
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut insecure: Vec<String> = Vec::new();
        for name in ["master.key", "jwt.key"] {
            let path = keys_dir.join(name);
            if let Ok(meta) = std::fs::metadata(&path) {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    insecure.push(format!("{name} is {mode:o}"));
                }
            }
        }
        if insecure.is_empty() {
            DoctorCheck {
                id: "key_files".into(),
                status: CheckStatus::Ok,
                message: format!("file-backed keys in {} are owner-only", keys_dir.display()),
                hint: None,
            }
        } else {
            DoctorCheck {
                id: "key_files".into(),
                status: CheckStatus::Fail,
                message: format!("insecure key permissions: {}", insecure.join(", ")),
                hint: Some("run: chmod 600 <data-dir>/keys/*.key".into()),
            }
        }
    }

    #[cfg(not(unix))]
    {
        DoctorCheck {
            id: "key_files".into(),
            status: CheckStatus::Skip,
            message: "key permission audit is Unix-only".into(),
            hint: None,
        }
    }
}

/// Report where the master key the daemon is using lives (OS keychain or
/// key file), and a plaintext key file left behind next to a keychain key.
fn check_master_key_source(
    source: Option<mcpmux_runtime::master_key::KeySource>,
    keys_dir: &std::path::Path,
) -> mcpmux_control::DoctorCheck {
    use mcpmux_control::{CheckStatus, DoctorCheck};
    use mcpmux_runtime::master_key::KeySource;

    let check = |status, message: String, hint: Option<&str>| DoctorCheck {
        id: "master_key".into(),
        status,
        message,
        hint: hint.map(str::to_string),
    };
    match source {
        Some(KeySource::Keychain) if keys_dir.join("master.key").exists() => check(
            CheckStatus::Warn,
            format!(
                "master key: {}; {} also holds a key that isn't in use",
                KeySource::Keychain,
                keys_dir.join("master.key").display()
            ),
            Some(
                "that file is a plaintext key on disk; remove it once you're sure no \
                 stored secrets were written with it",
            ),
        ),
        Some(source @ KeySource::Keychain) => {
            check(CheckStatus::Ok, format!("master key: {source}"), None)
        }
        Some(source @ KeySource::File) => check(
            CheckStatus::Ok,
            format!("master key: {source}"),
            Some(
                "the key is a file in the data directory; a Secret Service provider \
                 (e.g. gnome-keyring) keeps it out of the file system",
            ),
        ),
        None => check(
            CheckStatus::Skip,
            "master key: DPAPI (Windows)".into(),
            None,
        ),
    }
}

/// Does `command` resolve to an executable on the login-shell PATH (falling
/// back to the process PATH)? Mirrors the gateway's stdio resolution enough to
/// answer "will this server start?" without spawning it.
fn command_resolves(command: &str) -> bool {
    use mcpmux_gateway::pool::transport::shell_env;

    let shell_path = shell_env::get_shell_path();
    match shell_path {
        Some(path) => which::which_in(command, Some(path), ".")
            .or_else(|_| which::which_in(format!("{command}.exe"), Some(path), "."))
            .is_ok(),
        None => which::which(command).is_ok(),
    }
}

// =============================================================================
// Spaces
// =============================================================================

async fn spaces_list(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    let spaces = state.runtime.space_service.list().await?;
    Ok(serde_json::to_value(spaces).expect("Space is serializable"))
}

async fn spaces_get(
    state: &ControlState,
    p: SpacesGetParams,
) -> Result<serde_json::Value, ApiError> {
    let id = Uuid::parse_str(&p.space_id).map_err(|e| ApiError::invalid(e.to_string()))?;
    let space = state
        .runtime
        .space_service
        .get(&id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("space {} not found", p.space_id)))?;
    Ok(serde_json::to_value(space).expect("Space is serializable"))
}

async fn spaces_create(
    state: &ControlState,
    p: SpacesCreateParams,
) -> Result<serde_json::Value, ApiError> {
    let id =
        p.id.as_deref()
            .map(|raw| parse_uuid_param(raw, "space id"))
            .transpose()?;
    let space = state
        .runtime
        .space_service
        .create_with_id(id, p.name, p.icon)
        .await
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    state.emit(DomainEvent::SpaceCreated {
        space_id: space.id,
        name: space.name.clone(),
        icon: space.icon.clone(),
    });
    Ok(serde_json::to_value(space).expect("Space is serializable"))
}

async fn spaces_delete(
    state: &ControlState,
    p: SpacesDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let id = Uuid::parse_str(&p.space_id).map_err(|e| ApiError::invalid(e.to_string()))?;
    state
        .runtime
        .space_service
        .delete(&id)
        .await
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    state.emit(DomainEvent::SpaceDeleted { space_id: id });
    Ok(json!({"deleted": p.space_id}))
}

async fn spaces_set_default(
    state: &ControlState,
    p: SpacesSetDefaultParams,
) -> Result<serde_json::Value, ApiError> {
    let id = Uuid::parse_str(&p.space_id).map_err(|e| ApiError::invalid(e.to_string()))?;
    // `SpaceService` does not expose set_default; the repo trait does, and
    // this is exactly the operation the CLI needs (no desktop command exists).
    state
        .runtime
        .repositories
        .space
        .set_default(&id)
        .await
        .map_err(|e| ApiError::not_found(e.to_string()))?;
    Ok(json!({"default_space_id": p.space_id}))
}

/// Update a Space's display fields.
///
/// `SpaceService::rename` only covers the name; the desktop also edits the
/// icon and the description, so this goes through the repository to apply a
/// partial update and returns the whole updated Space.
async fn spaces_update(
    state: &ControlState,
    p: SpacesUpdateParams,
) -> Result<serde_json::Value, ApiError> {
    let id = Uuid::parse_str(&p.space_id).map_err(|e| ApiError::invalid(e.to_string()))?;
    let repo = &state.runtime.repositories.space;
    let mut space = repo
        .get(&id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("space {} not found", p.space_id)))?;

    if let Some(name) = p.name {
        space.name = name;
    }
    if let Some(icon) = p.icon {
        space.icon = icon;
    }
    if let Some(description) = p.description {
        space.description = description;
    }
    space.updated_at = chrono::Utc::now();

    repo.update(&space)
        .await
        .map_err(|e| ApiError::conflict(e.to_string()))?;

    state.emit(DomainEvent::SpaceUpdated {
        space_id: space.id,
        name: space.name.clone(),
    });
    Ok(serde_json::to_value(space).expect("Space is serializable"))
}

// =============================================================================
// Space base directories
// =============================================================================

async fn base_dirs_list(
    state: &ControlState,
    p: BaseDirsListParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, Some(&p.space_id)).await?;
    let dirs = state
        .runtime
        .repositories
        .space_base_dir
        .list_by_space(&space)
        .await?;
    Ok(serde_json::to_value(dirs).expect("SpaceBaseDir is serializable"))
}

async fn base_dirs_add(
    state: &ControlState,
    p: BaseDirsAddParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, Some(&p.space_id)).await?;
    let normalized = match mcpmux_core::validate_workspace_root(&p.path) {
        mcpmux_core::WorkspaceRootValidation::Ok { normalized } => normalized,
        mcpmux_core::WorkspaceRootValidation::Empty => {
            return Err(ApiError::invalid("path is empty"))
        }
        mcpmux_core::WorkspaceRootValidation::Invalid { reason } => {
            return Err(ApiError::invalid(reason))
        }
    };
    let dir = state
        .runtime
        .repositories
        .space_base_dir
        .add(&space, &normalized)
        .await
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    Ok(serde_json::to_value(dir).expect("SpaceBaseDir is serializable"))
}

async fn base_dirs_remove(
    state: &ControlState,
    p: BaseDirsRemoveParams,
) -> Result<serde_json::Value, ApiError> {
    state
        .runtime
        .repositories
        .space_base_dir
        .remove(&p.id)
        .await?;
    Ok(json!({"removed": p.id}))
}

// =============================================================================
// Feature sets
// =============================================================================

async fn feature_sets_list(
    state: &ControlState,
    p: FeatureSetsListParams,
) -> Result<serde_json::Value, ApiError> {
    let sets = match p.space_id {
        Some(raw) => {
            let space = resolve_space(state, Some(&raw)).await?;
            state
                .runtime
                .repositories
                .feature_set
                .list_by_space(&space.to_string())
                .await?
        }
        None => state.runtime.repositories.feature_set.list().await?,
    };
    Ok(serde_json::to_value(sets).expect("FeatureSet is serializable"))
}

async fn feature_sets_get(
    state: &ControlState,
    p: FeatureSetsGetParams,
) -> Result<serde_json::Value, ApiError> {
    let set = state
        .runtime
        .repositories
        .feature_set
        .get_with_members(&p.id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("feature set {} not found", p.id)))?;
    Ok(serde_json::to_value(set).expect("FeatureSet is serializable"))
}

async fn feature_sets_create(
    state: &ControlState,
    p: FeatureSetsCreateParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, Some(&p.space_id)).await?;
    let set = state
        .permission_app_service()
        .create_feature_set(&space.to_string(), &p.name, p.description, p.icon)
        .await?;
    Ok(serde_json::to_value(set).expect("FeatureSet is serializable"))
}

async fn feature_sets_update(
    state: &ControlState,
    p: FeatureSetsUpdateParams,
) -> Result<serde_json::Value, ApiError> {
    let set = state
        .permission_app_service()
        .update_feature_set(&p.id, p.name, p.description, p.icon)
        .await?;
    Ok(serde_json::to_value(set).expect("FeatureSet is serializable"))
}

async fn feature_sets_delete(
    state: &ControlState,
    p: FeatureSetsDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    state
        .permission_app_service()
        .delete_feature_set(&p.id)
        .await
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    Ok(json!({"deleted": p.id}))
}

/// Add a server's discovered features to a FeatureSet. This is how an operator
/// grants tools to clients: a freshly-installed server's features are cached
/// but not visible until included in some FeatureSet a session resolves to.
async fn feature_sets_add_member(
    state: &ControlState,
    p: FeatureSetsAddMemberParams,
) -> Result<serde_json::Value, ApiError> {
    let feature_set = state
        .runtime
        .repositories
        .feature_set
        .get(&p.feature_set_id)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(format!("feature set {} not found", p.feature_set_id))
        })?;
    let space = feature_set_space(state, &feature_set, p.space_id.as_deref()).await?;

    let mode = match p.mode.as_deref() {
        None | Some("include") => MemberMode::Include,
        Some("exclude") => MemberMode::Exclude,
        Some(other) => {
            return Err(ApiError::invalid(format!(
                "mode must be 'include' or 'exclude', got '{other}'"
            )))
        }
    };

    // Exactly one feature, by row id: what the desktop's repository adds.
    if let Some(raw) = p.feature_id.as_deref() {
        let feature_id = parse_uuid_param(raw, "feature id")?;
        let feature = state
            .runtime
            .repositories
            .server_feature_core
            .get(&feature_id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("feature {raw} not found")))?;
        if feature.space_id != space.to_string() {
            return Err(ApiError::invalid(format!(
                "feature {raw} belongs to another space than feature set {}",
                feature_set.id
            )));
        }
        state
            .runtime
            .repositories
            .feature_set
            .add_feature_member(&feature_set.id, raw, mode)
            .await?;
        state.emit(DomainEvent::FeatureSetMembersChanged {
            space_id: space,
            feature_set_id: feature_set.id.clone(),
            added_count: 1,
            removed_count: 0,
        });
        return Ok(json!({
            "feature_set_id": feature_set.id,
            "server_id": feature.server_id,
            "added": 1,
        }));
    }

    let feature_type = match p.feature_type.as_deref() {
        Some(raw) => Some(
            FeatureType::parse(raw)
                .ok_or_else(|| ApiError::invalid(format!("unknown feature type '{raw}'")))?,
        ),
        None => None,
    };

    let features = state
        .runtime
        .repositories
        .server_feature_core
        .list_for_server(&space.to_string(), &p.server_id)
        .await?;

    let mut added = 0;
    for feature in features {
        if let Some(ref want) = feature_type {
            if &feature.feature_type != want {
                continue;
            }
        }
        if let Some(ref needle) = p.name {
            if !feature.feature_name.contains(needle.as_str()) {
                continue;
            }
        }
        state
            .runtime
            .repositories
            .feature_set
            .add_feature_member(&feature_set.id, &feature.id.to_string(), mode)
            .await?;
        added += 1;
    }

    if added == 0 {
        return Err(ApiError::not_found(format!(
            "no discovered features for {} in space {} matched",
            p.server_id, space
        )));
    }

    state.emit(DomainEvent::FeatureSetMembersChanged {
        space_id: space,
        feature_set_id: feature_set.id.clone(),
        added_count: added,
        removed_count: 0,
    });

    Ok(json!({
        "feature_set_id": feature_set.id,
        "server_id": p.server_id,
        "added": added,
    }))
}

/// Remove feature members from a FeatureSet, either by feature row id or by
/// (server, feature name).
async fn feature_sets_remove_member(
    state: &ControlState,
    p: FeatureSetsRemoveMemberParams,
) -> Result<serde_json::Value, ApiError> {
    let feature_set = state
        .runtime
        .repositories
        .feature_set
        .get(&p.feature_set_id)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(format!("feature set {} not found", p.feature_set_id))
        })?;
    let space = feature_set_space(state, &feature_set, p.space_id.as_deref()).await?;

    let feature_id = if p.by_name {
        let server_id = p
            .server_id
            .as_deref()
            .ok_or_else(|| ApiError::invalid("server_id is required with by_name"))?;
        let features = state
            .runtime
            .repositories
            .server_feature_core
            .list_for_server(&space.to_string(), server_id)
            .await?;
        features
            .into_iter()
            .find(|f| f.feature_name == p.feature_id)
            .map(|f| f.id.to_string())
            .ok_or_else(|| ApiError::not_found(format!("feature {} not found", p.feature_id)))?
    } else {
        p.feature_id.clone()
    };

    state
        .runtime
        .repositories
        .feature_set
        .remove_feature_member(&feature_set.id, &feature_id)
        .await?;

    state.emit(DomainEvent::FeatureSetMembersChanged {
        space_id: space,
        feature_set_id: feature_set.id.clone(),
        added_count: 0,
        removed_count: 1,
    });

    Ok(json!({
        "feature_set_id": feature_set.id,
        "removed": feature_id,
    }))
}

/// Resolve feature-set ids for a binding, rejecting unknown ones.
async fn validate_feature_set_ids(state: &ControlState, ids: &[String]) -> Result<(), ApiError> {
    for id in ids {
        if state
            .runtime
            .repositories
            .feature_set
            .get(id)
            .await?
            .is_none()
        {
            return Err(ApiError::not_found(format!("feature set {id} not found")));
        }
    }
    Ok(())
}

// =============================================================================
// Installed servers
// =============================================================================

async fn servers_list(
    state: &ControlState,
    p: ServersListParams,
) -> Result<serde_json::Value, ApiError> {
    let rows = match &p.space_id {
        Some(raw) => {
            let space = resolve_space(state, Some(raw)).await?;
            state
                .runtime
                .repositories
                .installed_server
                .list_for_space(&space.to_string())
                .await?
        }
        None => state.runtime.repositories.installed_server.list().await?,
    };

    let mut out = Vec::with_capacity(rows.len());
    for server in rows {
        let status = match Uuid::parse_str(&server.space_id) {
            Ok(space) => {
                let key = ServerKey::new(space, server.server_id.clone());
                state.server_manager.get_status(&key).await
            }
            Err(_) => None,
        };
        let (status, message) = match status {
            Some((status, _, _, message)) => (status, message),
            None => (ConnectionStatus::Disconnected, None),
        };
        out.push(json!({
            "id": server.id,
            "space_id": server.space_id,
            "server_id": server.server_id,
            "name": server.display_name(),
            "enabled": server.enabled,
            "oauth_connected": server.oauth_connected,
            "status": status,
            "message": message,
        }));
    }
    Ok(serde_json::Value::Array(out))
}

async fn servers_inspect(
    state: &ControlState,
    p: ServersInspectParams,
) -> Result<serde_json::Value, ApiError> {
    let all = state.runtime.repositories.installed_server.list().await?;
    let rows: Vec<_> = all
        .into_iter()
        .filter(|s| s.server_id == p.server_id)
        .collect();
    if rows.is_empty() {
        return Err(ApiError::not_found(format!(
            "no installation of {} in any space",
            p.server_id
        )));
    }

    let mut out = Vec::with_capacity(rows.len());
    for server in rows {
        let definition: Option<ServerDefinition> = server.get_definition();
        let (transport, inputs) = match &definition {
            Some(def) => {
                let transport = match &def.transport {
                    TransportConfig::Stdio { .. } => "stdio",
                    TransportConfig::Http { .. } => "http",
                };
                let inputs: Vec<&str> = def
                    .transport
                    .metadata()
                    .inputs
                    .iter()
                    .map(|i| i.id.as_str())
                    .collect();
                (transport, inputs)
            }
            None => ("unknown", Vec::new()),
        };
        let mut configured_inputs: Vec<String> = server.input_values.keys().cloned().collect();
        if let Some(pid) = server.credential_profile_id {
            if let Ok(Some(summary)) = state
                .runtime
                .repositories
                .credential_profile
                .get_summary(&pid)
                .await
            {
                for key in summary.input_keys {
                    if !configured_inputs.contains(&key) {
                        configured_inputs.push(key);
                    }
                }
            }
        }
        configured_inputs.sort();
        // Never echo input/env/header *values* — they may hold secrets.
        out.push(json!({
            "id": server.id,
            "space_id": server.space_id,
            "server_id": server.server_id,
            "name": server.display_name(),
            "enabled": server.enabled,
            "oauth_connected": server.oauth_connected,
            "credential_profile_id": server.credential_profile_id,
            "transport": transport,
            "declared_inputs": inputs,
            "configured_inputs": configured_inputs,
            "env_overrides": server.env_overrides.keys().collect::<Vec<_>>(),
            "extra_headers": server.extra_headers.keys().collect::<Vec<_>>(),
            // Appended arguments can carry secrets (`--api-key=…`) too.
            "args_append": server.args_append.len(),
        }));
    }
    Ok(serde_json::Value::Array(out))
}

/// List the cached (discovered) features for a server in a Space.
async fn servers_features(
    state: &ControlState,
    p: ServersFeaturesParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let feature_type = match p.feature_type.as_deref() {
        Some(raw) => Some(
            FeatureType::parse(raw)
                .ok_or_else(|| ApiError::invalid(format!("unknown feature type '{raw}'")))?,
        ),
        None => None,
    };

    let features = state
        .runtime
        .repositories
        .server_feature_core
        .list_for_server(&space.to_string(), &p.server_id)
        .await?;

    let features = features
        .into_iter()
        .filter(|f| feature_type.as_ref().is_none_or(|t| &f.feature_type == t));
    if p.full {
        let rows: Vec<_> = features.collect();
        return Ok(serde_json::to_value(rows).expect("ServerFeature is serializable"));
    }
    let out: Vec<_> = features
        .map(|f| {
            json!({
                "id": f.id,
                "feature_type": f.feature_type,
                "feature_name": f.feature_name,
                "qualified_name": f.qualified_name(),
                "available": f.is_available,
            })
        })
        .collect();
    Ok(serde_json::Value::Array(out))
}

/// Refresh the catalog (honouring the `refresh` flag and the 5-minute cache)
/// and return a serialisable summary of each matching definition.
async fn registry_catalog(
    state: &ControlState,
    query: Option<&str>,
    category: Option<&str>,
    refresh: bool,
) -> Result<Vec<serde_json::Value>, ApiError> {
    if refresh {
        if let Err(e) = state.runtime.server_discovery.refresh().await {
            warn!(error = %e, "[control] registry refresh failed; using cache");
        }
    } else if let Err(e) = state.runtime.server_discovery.refresh_if_needed().await {
        warn!(error = %e, "[control] registry refresh-if-needed failed; using cache");
    }

    let mut servers = match query {
        Some(q) if !q.trim().is_empty() => state.runtime.server_discovery.search(q).await,
        _ => state.runtime.server_discovery.list().await,
    };

    if let Some(category) = category {
        let needle = category.to_lowercase();
        servers.retain(|s| {
            s.categories
                .iter()
                .any(|c| c.to_lowercase() == needle || c.to_lowercase().contains(&needle))
        });
    }

    // Mark which definitions already have an installation in any Space.
    let installed_ids: std::collections::HashSet<String> = state
        .runtime
        .repositories
        .installed_server
        .list()
        .await?
        .into_iter()
        .map(|s| s.server_id)
        .collect();

    Ok(servers
        .into_iter()
        .map(|s| {
            let transport = match &s.transport {
                TransportConfig::Stdio { .. } => "stdio",
                TransportConfig::Http { .. } => "http",
            };
            let auth = match &s.auth {
                None => "none",
                Some(mcpmux_core::domain::AuthConfig::None) => "none",
                Some(mcpmux_core::domain::AuthConfig::ApiKey { .. }) => "api_key",
                Some(mcpmux_core::domain::AuthConfig::OptionalApiKey { .. }) => "optional_api_key",
                Some(mcpmux_core::domain::AuthConfig::Basic { .. }) => "basic",
                Some(mcpmux_core::domain::AuthConfig::Oauth) => "oauth",
            };
            let source = match &s.source {
                mcpmux_core::ServerSource::UserSpace { .. } => "user_space",
                mcpmux_core::ServerSource::PrivateLibrary => "private_library",
                mcpmux_core::ServerSource::Bundled => "bundled",
                mcpmux_core::ServerSource::Registry { .. } => "registry",
            };
            json!({
                "id": s.id,
                "name": s.name,
                "alias": s.alias,
                "description": s.description,
                "transport": transport,
                "auth": auth,
                "categories": s.categories,
                "publisher": s.publisher.as_ref().map(|p| p.name.clone()),
                "source": source,
                "installed": installed_ids.contains(&s.id),
            })
        })
        .collect())
}

async fn registry_list(
    state: &ControlState,
    p: RegistryListParams,
) -> Result<serde_json::Value, ApiError> {
    let catalog =
        registry_catalog(state, p.query.as_deref(), p.category.as_deref(), p.refresh).await?;
    Ok(serde_json::Value::Array(catalog))
}

async fn registry_search(
    state: &ControlState,
    p: RegistrySearchParams,
) -> Result<serde_json::Value, ApiError> {
    let catalog = registry_catalog(state, Some(&p.query), p.category.as_deref(), p.refresh).await?;
    Ok(serde_json::Value::Array(catalog))
}

async fn library_list(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    let servers = state
        .runtime
        .server_discovery
        .private_library()
        .list()
        .await?;
    Ok(serde_json::to_value(servers).expect("ServerDefinition is serializable"))
}

async fn library_save(
    state: &ControlState,
    p: LibrarySaveParams,
) -> Result<serde_json::Value, ApiError> {
    let saved = state
        .runtime
        .server_discovery
        .private_library()
        .save(p.definition)
        .await
        .map_err(|e| ApiError::invalid(e.to_string()))?;
    state
        .runtime
        .server_discovery
        .reload_private_library()
        .await;

    let mut propagated_spaces = Vec::new();
    if p.propagate {
        let updated = state
            .server_app_service()
            .propagate_private_definition(&saved)
            .await?;
        for installed in &updated {
            propagated_spaces.push(installed.space_id.clone());
            if installed.enabled {
                if let Ok(space_uuid) = Uuid::parse_str(&installed.space_id) {
                    let key = ServerKey::new(space_uuid, &installed.server_id);
                    let _ = state.server_manager.cancel_auth(&key).await;
                    state
                        .pool_service
                        .remove_instance(space_uuid, &installed.server_id);
                    state.server_manager.set_connecting(&key).await;
                    let transport = match resolve_transport_config(
                        &saved.transport,
                        installed,
                        Some(state.runtime.repositories.credential_profile.as_ref()),
                        Some(state.runtime.data_dir.as_path()),
                    )
                    .await
                    {
                        Ok(t) => t,
                        Err(e) => {
                            state.server_manager.set_error(&key, e.to_string()).await;
                            mark_unavailable(state, space_uuid, &installed.server_id).await;
                            continue;
                        }
                    };
                    let ctx =
                        ConnectionContext::auto(space_uuid, installed.server_id.clone(), transport);
                    match state.pool_service.connect_server(&ctx).await {
                        ConnectionResult::Connected { features, .. } => {
                            state.server_manager.set_connected(&key, features).await;
                        }
                        ConnectionResult::OAuthRequired { .. } => {
                            state.server_manager.set_auth_required(&key, None).await;
                            mark_unavailable(state, space_uuid, &installed.server_id).await;
                        }
                        ConnectionResult::Failed { error } => {
                            state.server_manager.set_error(&key, error).await;
                            mark_unavailable(state, space_uuid, &installed.server_id).await;
                        }
                    }
                }
            }
        }
    }

    Ok(json!({
        "definition": saved,
        "propagated_spaces": propagated_spaces,
    }))
}

async fn library_delete(
    state: &ControlState,
    p: LibraryDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let deleted = state
        .runtime
        .server_discovery
        .private_library()
        .delete(&p.server_id)
        .await?;
    if deleted {
        state
            .runtime
            .server_discovery
            .reload_private_library()
            .await;
    }
    Ok(json!({
        "server_id": p.server_id,
        "deleted": deleted,
    }))
}

async fn servers_add(
    state: &ControlState,
    p: ServersAddParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;

    // Refresh from the registry, but fall back to the on-disk cache when the
    // host is offline — the definition may still be cached from a prior run.
    if let Err(e) = state.runtime.server_discovery.refresh_if_needed().await {
        warn!(error = %e, "[control] registry refresh failed; using cache");
    }
    let definition = state
        .runtime
        .server_discovery
        .get(&p.server_id)
        .await
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "server definition {} not found (registry offline and not cached?)",
                p.server_id
            ))
        })?;
    if !mcpmux_core::transport_matches_shown(&definition, p.expected_transport.as_ref()) {
        return Err(ApiError::conflict(mcpmux_core::DEFINITION_CHANGED));
    }

    let mut inputs = p.inputs;
    restore_redacted(&mut inputs, None, "input")?;
    let installed = state
        .server_app_service()
        .install(space, &p.server_id, &definition, inputs)
        .await
        .map_err(|e| ApiError::conflict(e.to_string()))?;

    Ok(serde_json::to_value(InstalledServerRef {
        id: installed.id.to_string(),
        space_id: installed.space_id,
        server_id: installed.server_id,
        enabled: installed.enabled,
    })
    .expect("InstalledServerRef is serializable"))
}

fn is_windows_reserved_name(id: &str) -> bool {
    let stem = id.split('.').next().unwrap_or(id);
    matches!(
        stem,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

fn validate_custom_server_params(p: &ServersCreateParams) -> Result<String, ApiError> {
    let normalized_id = mcpmux_core::UserServerEntry::normalize_server_id(&p.server_id);
    let valid_bounds = normalized_id
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && normalized_id
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if p.server_id.trim().is_empty()
        || !valid_bounds
        || normalized_id.contains("..")
        || is_windows_reserved_name(&normalized_id)
    {
        return Err(ApiError::invalid(
            "server_id must start and end with an alphanumeric character and must not contain '..' or a reserved device name",
        ));
    }

    match (&p.command, &p.url) {
        (Some(_), Some(_)) => {
            return Err(ApiError::invalid(
                "specify either command (stdio) or url (http), not both",
            ));
        }
        (None, None) => {
            return Err(ApiError::invalid(
                "specify either command (stdio) or url (http)",
            ));
        }
        (Some(command), None) => {
            if command.trim().is_empty() {
                return Err(ApiError::invalid("command cannot be empty"));
            }
            if !p.headers.is_empty() {
                return Err(ApiError::invalid(
                    "headers can only be used with an http url",
                ));
            }
        }
        (None, Some(raw_url)) => {
            let trimmed = raw_url.trim();
            if trimmed.is_empty() {
                return Err(ApiError::invalid("url cannot be empty"));
            }
            if !trimmed.contains("${input:") {
                let parsed = url::Url::parse(trimmed)
                    .map_err(|e| ApiError::invalid(format!("invalid url '{trimmed}': {e}")))?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(ApiError::invalid(format!(
                        "url scheme must be http or https, got '{}'",
                        parsed.scheme()
                    )));
                }
            } else {
                let lower = trimmed.to_ascii_lowercase();
                if !(lower.starts_with("http://")
                    || lower.starts_with("https://")
                    || trimmed.starts_with("${input:"))
                {
                    return Err(ApiError::invalid("url must use http:// or https://"));
                }
            }
            if !p.args.is_empty() || !p.env.is_empty() {
                return Err(ApiError::invalid(
                    "args and env can only be used with a stdio command",
                ));
            }
        }
    }

    Ok(normalized_id)
}

fn space_file_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Hold both locks a Space-file edit and its sync need: this daemon's own
/// (so its tasks queue without a polling wait) and the one shared with other
/// processes, such as an attached desktop editing or syncing the same file
/// (see [`mcpmux_core::lock_space_files`]).
async fn lock_space_files(
    state: &ControlState,
) -> Result<
    (
        tokio::sync::MutexGuard<'static, ()>,
        mcpmux_core::SpaceFilesLock,
    ),
    ApiError,
> {
    let guard = space_file_lock().lock().await;
    let files = mcpmux_core::lock_space_files(&state.runtime.spaces_dir)
        .await
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    Ok((guard, files))
}

fn write_space_file_atomically(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", Uuid::new_v4()));
    let mut file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&tmp)?
    };
    use std::io::Write;
    if let Err(e) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

async fn servers_create(
    state: &ControlState,
    p: ServersCreateParams,
) -> Result<serde_json::Value, ApiError> {
    let _space_guard = lock_space_files(state).await?;
    let normalized_id = validate_custom_server_params(&p)?;
    refuse_placeholders(
        p.args
            .iter()
            .chain(p.env.values())
            .chain(p.headers.values()),
        "the new server's definition",
    )?;
    let space = resolve_space(state, p.space_id.as_deref()).await?;

    if state
        .runtime
        .repositories
        .installed_server
        .get_by_server_id(&space.to_string(), &normalized_id)
        .await?
        .is_some()
    {
        return Err(ApiError::conflict(format!(
            "server {normalized_id} is already installed in space {space}"
        )));
    }

    let space_config =
        mcpmux_core::get_space_config_path(&state.runtime.spaces_dir, &space.to_string())
            .map_err(|e| ApiError::invalid(e.to_string()))?;

    let (mut doc, backup) = if space_config.is_file() {
        let raw = std::fs::read_to_string(&space_config).map_err(|e| {
            ApiError::internal(format!("cannot read {}: {e}", space_config.display()))
        })?;
        let mut parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            ApiError::internal(format!("{} is not valid JSON: {e}", space_config.display()))
        })?;
        let obj = parsed.as_object_mut().ok_or_else(|| {
            ApiError::internal(format!(
                "{} root must be a JSON object",
                space_config.display()
            ))
        })?;
        if !obj.contains_key("mcpServers") {
            obj.insert("mcpServers".into(), json!({}));
        }
        let servers = obj
            .get("mcpServers")
            .and_then(|v| v.as_object())
            .ok_or_else(|| {
                ApiError::internal(format!(
                    "{} has non-object mcpServers",
                    space_config.display()
                ))
            })?;
        if servers
            .keys()
            .any(|k| mcpmux_core::UserServerEntry::normalize_server_id(k) == normalized_id)
        {
            return Err(ApiError::conflict(format!(
                "server {normalized_id} already exists in space {space}"
            )));
        }
        let bak = space_config.with_extension(format!("json.mcpmux-tmp-bak.{}", Uuid::new_v4()));
        std::fs::copy(&space_config, &bak)
            .map_err(|e| ApiError::internal(format!("backup failed: {e}")))?;
        (parsed, Some(bak))
    } else {
        (json!({ "mcpServers": {} }), None)
    };

    let mut entry = serde_json::Map::new();
    let display_name = p.name.clone().or_else(|| {
        if normalized_id != p.server_id {
            Some(p.server_id.clone())
        } else {
            None
        }
    });
    if let Some(name) = display_name.filter(|s| !s.trim().is_empty()) {
        entry.insert("name".into(), json!(name.trim()));
    }
    if let Some(description) = p.description.filter(|s| !s.is_empty()) {
        entry.insert("description".into(), json!(description));
    }
    if let Some(alias) = p.alias.filter(|s| !s.is_empty()) {
        entry.insert("alias".into(), json!(alias));
    }
    if let Some(icon) = p.icon.filter(|s| !s.is_empty()) {
        entry.insert("icon".into(), json!(icon));
    }
    if let Some(command) = p.command {
        entry.insert("command".into(), json!(command.trim()));
        if !p.args.is_empty() {
            entry.insert("args".into(), json!(p.args));
        }
        if !p.env.is_empty() {
            entry.insert("env".into(), json!(p.env));
        }
    } else if let Some(url) = p.url {
        entry.insert("url".into(), json!(url.trim()));
        if !p.headers.is_empty() {
            entry.insert("headers".into(), json!(p.headers));
        }
    }

    // Move literal env/header values of the new server into encrypted inputs
    // before writing `<space_id>.json` so secrets never touch disk in clear.
    let mut single_doc =
        json!({ "mcpServers": { &normalized_id: serde_json::Value::Object(entry) } });
    let moved = mcpmux_core::move_literal_values_to_inputs(&mut single_doc);
    let sanitized_entry = single_doc["mcpServers"][&normalized_id].clone();

    let mut combined_inputs = HashMap::new();
    for m in &moved {
        combined_inputs.extend(m.values.clone());
    }
    let mut create_inputs = p.inputs;
    restore_redacted(&mut create_inputs, None, "input")?;
    for (k, v) in create_inputs {
        if combined_inputs.contains_key(&k) {
            if let Some(ref bak) = backup {
                let _ = std::fs::remove_file(bak);
            }
            return Err(ApiError::invalid(format!(
                "input '{k}' conflicts with a literal env/header value; pass either a placeholder + --input or a literal value"
            )));
        }
        combined_inputs.insert(k, v);
    }

    doc.get_mut("mcpServers")
        .and_then(|v| v.as_object_mut())
        .expect("mcpServers was validated as an object")
        .insert(normalized_id.clone(), sanitized_entry);

    let mut content =
        serde_json::to_string_pretty(&doc).map_err(|e| ApiError::internal(e.to_string()))?;
    content.push('\n');
    if let Err(e) = write_space_file_atomically(&space_config, &content) {
        if let Some(ref bak) = backup {
            let _ = std::fs::remove_file(bak);
        }
        return Err(ApiError::internal(format!(
            "cannot write {}: {e}",
            space_config.display()
        )));
    }

    let sync = mcpmux_core::application::UserSpaceSyncService::new(
        state.runtime.repositories.installed_server.clone(),
    );
    if let Err(e) = sync.sync_from_file(&space.to_string(), &space_config).await {
        undo_import(&sync, &space.to_string(), &space_config, backup.as_deref()).await;
        if let Some(ref bak) = backup {
            let _ = std::fs::remove_file(bak);
        }
        return Err(ApiError::invalid(format!("{e:#}")));
    }

    let mut installed = match find_installed(state, space, &normalized_id).await {
        Ok(server) => server,
        Err(e) => {
            undo_import(&sync, &space.to_string(), &space_config, backup.as_deref()).await;
            if let Some(ref bak) = backup {
                let _ = std::fs::remove_file(bak);
            }
            return Err(e);
        }
    };

    if !combined_inputs.is_empty() {
        let mut inputs = installed.input_values.clone();
        inputs.extend(combined_inputs);
        match state
            .server_app_service()
            .update_config(space, &normalized_id, inputs, None, None, None, None)
            .await
        {
            Ok(updated) => installed = updated,
            Err(e) => {
                undo_import(&sync, &space.to_string(), &space_config, backup.as_deref()).await;
                if let Some(ref bak) = backup {
                    let _ = std::fs::remove_file(bak);
                }
                return Err(ApiError::internal(e.to_string()));
            }
        }
    }

    // Start disabled until explicitly connected below so a failed `--enable`
    // doesn't leave an unconnected server marked `enabled = true`.
    if let Err(e) = state
        .runtime
        .repositories
        .installed_server
        .set_enabled(&installed.id, false)
        .await
    {
        undo_import(&sync, &space.to_string(), &space_config, backup.as_deref()).await;
        if let Some(ref bak) = backup {
            let _ = std::fs::remove_file(bak);
        }
        return Err(ApiError::internal(e.to_string()));
    }
    installed.enabled = false;

    // Clean up temporary rollback backup now that the Space file + DB state succeeded.
    if let Some(ref bak) = backup {
        let _ = std::fs::remove_file(bak);
    }
    // The file and its rows are done: release the Space files before a
    // connect that can take minutes, or every other edit (an attached
    // desktop's included) waits on it.
    drop(_space_guard);

    state.runtime.server_discovery.reload_user_spaces().await;
    state.emit(DomainEvent::ServerInstalled {
        space_id: space,
        server_id: normalized_id.clone(),
        server_name: installed.display_name().to_string(),
    });

    if p.enable {
        if let Err(err) = enable_and_connect_server(state, space, &installed).await {
            let _ = state
                .runtime
                .repositories
                .installed_server
                .set_enabled(&installed.id, false)
                .await;
            return Err(err);
        }
    }

    Ok(serde_json::to_value(InstalledServerRef {
        id: installed.id.to_string(),
        space_id: installed.space_id,
        server_id: installed.server_id,
        enabled: p.enable,
    })
    .expect("InstalledServerRef is serializable"))
}

async fn servers_configure(
    state: &ControlState,
    p: ServersConfigureParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let installed = find_installed(state, space, &p.server_id).await?;

    // Guard against silent drift when a server is linked to a CredentialProfile:
    // reject overriding keys that are owned by the linked profile.
    if let (Some(pid), Some(input_changes)) = (installed.credential_profile_id, p.inputs.as_ref()) {
        if let Ok(Some(summary)) = state
            .runtime
            .repositories
            .credential_profile
            .get_summary(&pid)
            .await
        {
            if let Some(conflict_key) = input_changes
                .keys()
                .find(|k| summary.input_keys.contains(k))
            {
                return Err(ApiError::conflict(format!(
                    "input '{}' is managed by credential profile '{}'; update the profile or unlink it before editing this input directly",
                    conflict_key, summary.name
                )));
            }
        }
    }

    // `update_config` replaces whole maps, so merge the caller's changes
    // into the stored values first: a partial file must not erase keys
    // (e.g. a stored API key) it does not mention.
    let mut input_changes = p.inputs;
    if let Some(changes) = input_changes.as_mut() {
        restore_redacted_changes(changes, &installed.input_values, "input")?;
    }
    let mut env_changes = p.env;
    if let Some(changes) = env_changes.as_mut() {
        restore_redacted_changes(changes, &installed.env_overrides, "environment override")?;
    }
    let mut header_changes = p.headers;
    if let Some(changes) = header_changes.as_mut() {
        restore_redacted_changes(changes, &installed.extra_headers, "header override")?;
    }
    let mut args = p.args;
    if let Some(args) = args.as_mut() {
        restore_redacted_args(args, &installed.args_append)?;
    }
    let inputs = merge_settings(installed.input_values.clone(), input_changes);
    let env =
        env_changes.map(|changes| merge_settings(installed.env_overrides.clone(), Some(changes)));
    let headers = header_changes
        .map(|changes| merge_settings(installed.extra_headers.clone(), Some(changes)));
    let updated = state
        .server_app_service()
        .update_config(space, &p.server_id, inputs, env, args, headers, None)
        .await?;

    Ok(serde_json::to_value(InstalledServerRef {
        id: updated.id.to_string(),
        space_id: updated.space_id,
        server_id: updated.server_id,
        enabled: updated.enabled,
    })
    .expect("InstalledServerRef is serializable"))
}

/// Apply key-level changes to a stored map: `Some(value)` sets the key,
/// `None` removes it, unmentioned keys are kept.
/// The input ids of `server` whose values are secrets: those its definition
/// marks secret, and any value it holds for an input the definition does not
/// declare (literal values moved out of an imported config can be keys).
fn secret_input_ids(server: &mcpmux_core::InstalledServer) -> std::collections::HashSet<String> {
    let declared: HashMap<String, bool> = server
        .get_definition()
        .map(|d| {
            d.transport
                .metadata()
                .inputs
                .iter()
                .map(|input| (input.id.clone(), input.secret))
                .collect()
        })
        .unwrap_or_default();
    server
        .input_values
        .keys()
        .filter(|id| declared.get(*id).copied().unwrap_or(true))
        .cloned()
        .collect()
}

/// `server` as reads return it: secret input values replaced by
/// [`REDACTED_SECRET`].
fn redact_server_secrets(mut server: mcpmux_core::InstalledServer) -> mcpmux_core::InstalledServer {
    let secret = secret_input_ids(&server);
    for (id, value) in server.input_values.iter_mut() {
        if secret.contains(id) && !value.is_empty() {
            *value = REDACTED_SECRET.to_string();
        }
    }
    // Overrides are free text the user typed (`Authorization: Bearer ...`,
    // `API_KEY=...`), with no definition to say which are secret: like
    // `config.export` without `include_secrets`, hide them all.
    for value in server
        .env_overrides
        .values_mut()
        .chain(server.extra_headers.values_mut())
    {
        if !value.is_empty() {
            *value = REDACTED_SECRET.to_string();
        }
    }
    let tag = args_tag(&server.args_append);
    for (index, arg) in server.args_append.iter_mut().enumerate() {
        if !arg.is_empty() {
            *arg = format!("{REDACTED_SECRET}#{index}@{tag}");
        }
    }
    server
}

/// The key [`args_tag`] is keyed with.
static ARGS_TAG_KEY: std::sync::OnceLock<ring::hmac::Key> = std::sync::OnceLock::new();

/// Key [`args_tag`] with the key kept in `<data_dir>/redaction.key`, created
/// on first use, so placeholders read before a daemon restart still match
/// after it. Without it (unwritable data directory, tests) the key is drawn
/// per process, and a restart only makes old placeholders stale.
pub fn init_args_tag_key(data_dir: &std::path::Path) {
    match load_or_create_tag_key(&data_dir.join("redaction.key")) {
        Ok(key) => {
            let _ = ARGS_TAG_KEY.set(ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key));
        }
        Err(e) => {
            tracing::warn!(error = %e, "cannot keep the redaction key; placeholders go stale on restart")
        }
    }
}

fn load_or_create_tag_key(path: &std::path::Path) -> std::io::Result<[u8; 32]> {
    use ring::rand::SecureRandom;
    use std::io::Write;
    match std::fs::read(path) {
        Ok(bytes) => {
            if let Ok(key) = <[u8; 32]>::try_from(bytes.as_slice()) {
                return Ok(key);
            }
            // Not a key this daemon wrote: replace it.
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut key = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| std::io::Error::other("no system randomness"))?;
    let tmp = path.with_extension(format!("key.tmp.{}", Uuid::new_v4()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(&key)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(key)
}

/// A tag of a stored argument list, keyed with a secret only the daemon
/// holds: it tells whether the list changed since a read, without letting
/// anyone outside the daemon test guesses against it.
fn args_tag(args: &[String]) -> String {
    let key = ARGS_TAG_KEY.get_or_init(|| {
        let mut key = [0u8; 32];
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new()
            .fill(&mut key)
            .expect("system randomness");
        ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key)
    });
    let mut context = ring::hmac::Context::with_key(key);
    for arg in args {
        // Length-prefixed, so ["ab", "c"] and ["a", "bc"] differ.
        context.update(&(arg.len() as u64).to_le_bytes());
        context.update(arg.as_bytes());
    }
    let tag = context.sign();
    tag.as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// [`restore_redacted`] for argument overrides, whose placeholders carry the
/// index of the stored argument they stand for.
fn restore_redacted_args(incoming: &mut [String], stored: &[String]) -> Result<(), ApiError> {
    let tag = args_tag(stored);
    for arg in incoming.iter_mut() {
        let Some(rest) = arg.strip_prefix(REDACTED_SECRET) else {
            if arg.contains(REDACTED_SECRET) {
                return Err(ApiError::invalid(
                    "an argument override contains the redaction placeholder; clear it and \
                     enter the whole value",
                ));
            }
            continue;
        };
        let Some((index, read_tag)) = rest.strip_prefix('#').and_then(|r| r.split_once('@')) else {
            return Err(ApiError::invalid(
                "an argument override holds a malformed redaction placeholder; enter the value",
            ));
        };
        if read_tag != tag {
            // The stored list changed since the caller read it: an index
            // into the old list could pick another argument.
            return Err(ApiError::conflict(
                "the server's argument overrides changed since they were read; reload and \
                 try again",
            ));
        }
        let kept = index
            .parse::<usize>()
            .ok()
            .and_then(|index| stored.get(index));
        match kept {
            Some(kept) => *arg = kept.clone(),
            None => {
                return Err(ApiError::invalid(
                    "an argument override holds a redaction placeholder that stands for no \
                     stored argument; enter the value",
                ))
            }
        }
    }
    Ok(())
}

/// Refuse redaction placeholders where nothing is stored to restore them
/// from, such as a new server's definition.
fn refuse_placeholders<'a>(
    values: impl IntoIterator<Item = &'a String>,
    what: &str,
) -> Result<(), ApiError> {
    if values.into_iter().any(|v| v.contains(REDACTED_SECRET)) {
        return Err(ApiError::invalid(format!(
            "{what} holds the redaction placeholder; enter the value"
        )));
    }
    Ok(())
}

/// Put the stored value back wherever `incoming` carries the redaction
/// placeholder, as a read handed it out. A placeholder with nothing stored
/// behind it, or a value that merely contains it, is refused rather than
/// stored as the secret.
fn restore_redacted(
    incoming: &mut HashMap<String, String>,
    stored: Option<&HashMap<String, String>>,
    what: &str,
) -> Result<(), ApiError> {
    for (key, value) in incoming.iter_mut() {
        if value == REDACTED_SECRET {
            match stored.and_then(|s| s.get(key)) {
                Some(kept) => *value = kept.clone(),
                None => {
                    return Err(ApiError::invalid(format!(
                        "{what} '{key}' holds the redaction placeholder and nothing is stored \
                         for it; enter the value"
                    )))
                }
            }
        } else if value.contains(REDACTED_SECRET) {
            return Err(ApiError::invalid(format!(
                "{what} '{key}' contains the redaction placeholder; clear the field and enter \
                 the whole value"
            )));
        }
    }
    Ok(())
}

/// [`restore_redacted`] for `servers.configure`'s changes, where `None`
/// removes a key.
fn restore_redacted_changes(
    changes: &mut HashMap<String, Option<String>>,
    stored: &HashMap<String, String>,
    what: &str,
) -> Result<(), ApiError> {
    let mut values: HashMap<String, String> = changes
        .iter()
        .filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v)))
        .collect();
    restore_redacted(&mut values, Some(stored), what)?;
    for (key, value) in values {
        changes.insert(key, Some(value));
    }
    Ok(())
}

fn merge_settings(
    mut current: HashMap<String, String>,
    changes: Option<HashMap<String, Option<String>>>,
) -> HashMap<String, String> {
    for (key, value) in changes.unwrap_or_default() {
        match value {
            Some(value) => {
                current.insert(key, value);
            }
            None => {
                current.remove(&key);
            }
        }
    }
    current
}

async fn enable_and_connect_server(
    state: &ControlState,
    space: Uuid,
    installed: &mcpmux_core::InstalledServer,
) -> Result<ConnectionStatus, ApiError> {
    let definition = installed.get_definition().ok_or_else(|| {
        ApiError::invalid(format!(
            "server {} has no cached definition",
            installed.server_id
        ))
    })?;

    state
        .runtime
        .repositories
        .installed_server
        .set_enabled(&installed.id, true)
        .await?;

    let key = ServerKey::new(space, installed.server_id.clone());
    state.server_manager.set_connecting(&key).await;

    let transport = resolve_transport_config(
        &definition.transport,
        installed,
        Some(state.runtime.repositories.credential_profile.as_ref()),
        Some(state.runtime.data_dir.as_path()),
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let ctx = ConnectionContext::auto(space, installed.server_id.clone(), transport);
    match state.pool_service.connect_server(&ctx).await {
        ConnectionResult::Connected { features, .. } => {
            state.server_manager.set_connected(&key, features).await;
            Ok(ConnectionStatus::Connected)
        }
        ConnectionResult::OAuthRequired { .. } => {
            state.server_manager.set_auth_required(&key, None).await;
            mark_unavailable(state, space, &installed.server_id).await;
            Ok(ConnectionStatus::AuthRequired)
        }
        ConnectionResult::Failed { error } => {
            state.server_manager.set_error(&key, error.clone()).await;
            mark_unavailable(state, space, &installed.server_id).await;
            Err(ApiError::conflict(error))
        }
    }
}

async fn servers_enable(
    state: &ControlState,
    p: ServersTargetParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let installed = find_installed(state, space, &p.server_id).await?;
    let status = enable_and_connect_server(state, space, &installed).await?;
    // The UI (an attached desktop's included) reloads on this, as for a
    // `servers.save` that sets the flag.
    state.emit(DomainEvent::ServerEnabled {
        space_id: space,
        server_id: p.server_id.clone(),
    });

    Ok(json!({
        "id": installed.id,
        "space_id": space,
        "server_id": p.server_id,
        "enabled": true,
        "status": status,
    }))
}

/// Stop a server's running instance and any OAuth flow for it, and mark its
/// features unavailable. The row is left as it is.
async fn take_down_server(state: &ControlState, space: Uuid, server_id: &str) {
    state.pool_service.remove_instance(space, server_id);
    state
        .pool_service
        .oauth_manager()
        .cancel_flow_for_space(space, server_id);
    let key = ServerKey::new(space, server_id.to_string());
    state.server_manager.set_disconnected(&key).await;
    mark_unavailable(state, space, server_id).await;
}

async fn servers_disable(
    state: &ControlState,
    p: ServersTargetParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let installed = find_installed(state, space, &p.server_id).await?;

    take_down_server(state, space, &p.server_id).await;
    state
        .runtime
        .repositories
        .installed_server
        .set_enabled(&installed.id, false)
        .await?;
    state.emit(DomainEvent::ServerDisabled {
        space_id: space,
        server_id: p.server_id.clone(),
    });

    Ok(json!({
        "id": installed.id,
        "space_id": space,
        "server_id": p.server_id,
        "enabled": false,
    }))
}

async fn servers_remove(
    state: &ControlState,
    p: ServersRemoveParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    if p.row_only {
        let repo = &state.runtime.repositories.installed_server;
        let removed = match repo
            .get_by_server_id(&space.to_string(), &p.server_id)
            .await?
        {
            Some(installed) => {
                repo.uninstall(&installed.id).await?;
                true
            }
            None => false,
        };
        if removed {
            // The row is gone, so its server must not keep serving (the
            // credentials stay, as the repository's uninstall leaves them).
            take_down_server(state, space, &p.server_id).await;
            state.emit(DomainEvent::ServerUninstalled {
                space_id: space,
                server_id: p.server_id.clone(),
            });
        }
        return Ok(json!({"removed": removed, "server_id": p.server_id, "row_only": true}));
    }
    let installed = find_installed(state, space, &p.server_id).await?;

    state.pool_service.remove_instance(space, &p.server_id);
    state
        .pool_service
        .oauth_manager()
        .cancel_flow_for_space(space, &p.server_id);

    // Same teardown as `servers_disable`: otherwise the ServerManager keeps
    // reporting the removed server as connected until the daemon restarts.
    let key = ServerKey::new(space, p.server_id.clone());
    state.server_manager.set_disconnected(&key).await;
    mark_unavailable(state, space, &p.server_id).await;

    if let Err(e) = state
        .server_app_service()
        .uninstall(space, &p.server_id)
        .await
    {
        // Refused before removing anything (its Space file was busy): bring
        // back what was torn down above, or an enabled server stays stopped.
        let still = state
            .runtime
            .repositories
            .installed_server
            .get_by_server_id(&space.to_string(), &p.server_id)
            .await
            .ok()
            .flatten();
        if let Some(still) = still.filter(|s| s.enabled) {
            if let Err(reconnect) = enable_and_connect_server(state, space, &still).await {
                tracing::warn!(
                    server_id = %p.server_id,
                    error = %reconnect.message,
                    "could not reconnect a server whose removal failed"
                );
            }
        }
        return Err(e.into());
    }
    if installed.is_from_user_config() {
        state.runtime.server_discovery.reload_user_spaces().await;
    }

    Ok(json!({
        "removed": p.server_id,
        "id": installed.id,
        "space_id": space,
    }))
}

/// `servers.list-full` returns the complete rows, including configured input
/// values.
///
/// `servers.list` stays redacted on purpose: it is the method an operator CLI
/// prints, and it never echoes secret values. The desktop app attached to the
/// daemon is a different audience — it renders the configured inputs of a
/// server the user owns, over a peer-authenticated local socket — so it needs
/// the values back.
async fn servers_list_full(
    state: &ControlState,
    p: ServersListFullParams,
) -> Result<serde_json::Value, ApiError> {
    let rows = match &p.space_id {
        Some(raw) => {
            let space = resolve_space(state, Some(raw)).await?;
            state
                .runtime
                .repositories
                .installed_server
                .list_for_space(&space.to_string())
                .await?
        }
        None => state.runtime.repositories.installed_server.list().await?,
    };
    let rows: Vec<_> = rows.into_iter().map(redact_server_secrets).collect();
    Ok(serde_json::to_value(rows).expect("InstalledServer is serializable"))
}

/// `servers.get` returns one complete row by its id.
async fn servers_get(
    state: &ControlState,
    p: ServersGetParams,
) -> Result<serde_json::Value, ApiError> {
    let id = Uuid::parse_str(&p.id).map_err(|e| ApiError::invalid(e.to_string()))?;
    let server = state
        .runtime
        .repositories
        .installed_server
        .get(&id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("installed server {} not found", p.id)))?;
    Ok(serde_json::to_value(redact_server_secrets(server))
        .expect("InstalledServer is serializable"))
}

/// `servers.save` creates or replaces one row.
///
/// The daemon owns the write path: it goes through the repository so the
/// same validation, credential-profile guard and event emission apply as for
/// every other write, no matter whether the caller is the CLI or the desktop.
async fn servers_save(
    state: &ControlState,
    p: ServersSaveParams,
) -> Result<serde_json::Value, ApiError> {
    use mcpmux_control::server_fields;

    let repo = &state.runtime.repositories.installed_server;
    let existing = repo.get(&p.server.id).await?;
    let created = existing.is_none();
    let mut p = p;
    // Reads redact secrets; a row sent back keeps what is stored. Only the
    // maps this write stores are restored (and checked): a one-flag write
    // must not fail over a stale copy of a column it does not touch.
    let partial = !p.fields.is_empty();
    if !partial || p.fields.iter().any(|f| f == server_fields::INPUT_VALUES) {
        restore_redacted(
            &mut p.server.input_values,
            existing.as_ref().map(|e| &e.input_values),
            "input",
        )?;
    }
    if !partial {
        restore_redacted(
            &mut p.server.env_overrides,
            existing.as_ref().map(|e| &e.env_overrides),
            "environment override",
        )?;
        restore_redacted(
            &mut p.server.extra_headers,
            existing.as_ref().map(|e| &e.extra_headers),
            "header override",
        )?;
        restore_redacted_args(
            &mut p.server.args_append,
            existing
                .as_ref()
                .map_or(&[][..], |e| e.args_append.as_slice()),
        )?;
    }

    if !p.fields.is_empty() {
        // A partial write: only the named columns, each with its own
        // single-column update, so concurrent writes to other columns stay.
        if let Some(bad) = p.fields.iter().find(|f| {
            ![
                server_fields::OAUTH_CONNECTED,
                server_fields::INPUT_VALUES,
                server_fields::CACHED_DEFINITION,
                server_fields::ENABLED,
            ]
            .contains(&f.as_str())
        }) {
            return Err(ApiError::invalid(format!(
                "servers.save cannot write field '{bad}'"
            )));
        }
        if existing.is_none() {
            return Err(ApiError::not_found(format!(
                "installed server {} not found",
                p.server.id
            )));
        }
        for field in &p.fields {
            match field.as_str() {
                server_fields::OAUTH_CONNECTED => {
                    repo.set_oauth_connected(&p.server.id, p.server.oauth_connected)
                        .await?
                }
                server_fields::INPUT_VALUES => {
                    repo.update_inputs(&p.server.id, p.server.input_values.clone())
                        .await?
                }
                server_fields::ENABLED => {
                    repo.set_enabled(&p.server.id, p.server.enabled).await?;
                    let space_id = Uuid::parse_str(&p.server.space_id)
                        .map_err(|e| ApiError::invalid(format!("invalid space id: {e}")))?;
                    let server_id = p.server.server_id.clone();
                    if !p.server.enabled {
                        // A disabled server must not keep serving: the
                        // desktop's own teardown is a no-op when attached.
                        // Enabling stays a flag; the caller connects.
                        take_down_server(state, space_id, &server_id).await;
                    }
                    state.emit(if p.server.enabled {
                        DomainEvent::ServerEnabled {
                            space_id,
                            server_id,
                        }
                    } else {
                        DomainEvent::ServerDisabled {
                            space_id,
                            server_id,
                        }
                    });
                }
                _ => {
                    repo.update_cached_definition(
                        &p.server.id,
                        p.server.server_name.clone(),
                        p.server.cached_definition.clone(),
                    )
                    .await?
                }
            }
        }
    } else {
        match existing {
            Some(stored) => {
                // A whole row is a read-modify-write: the caller read it, then
                // changed its configuration. The two flags the daemon changes
                // on its own (a finished OAuth flow, a disable from the CLI or
                // a credential profile) may have moved since, and they change
                // only through their own fields, so the stored ones are kept.
                p.server.enabled = stored.enabled;
                p.server.oauth_connected = stored.oauth_connected;
                repo.update(&p.server)
                    .await
                    .map_err(|e| ApiError::conflict(e.to_string()))?
            }
            None => repo
                .install(&p.server)
                .await
                .map_err(|e| ApiError::conflict(e.to_string()))?,
        }
    }

    let space_id = Uuid::parse_str(&p.server.space_id)
        .map_err(|e| ApiError::invalid(format!("invalid space id: {e}")))?;
    // A new row is an install, as ServerAppService::install reports it
    // locally (the attached desktop's own event bus reaches no one).
    state.emit(if created {
        DomainEvent::ServerInstalled {
            space_id,
            server_id: p.server.server_id.clone(),
            server_name: p
                .server
                .server_name
                .clone()
                .unwrap_or_else(|| p.server.server_id.clone()),
        }
    } else {
        DomainEvent::ServerConfigUpdated {
            space_id,
            server_id: p.server.server_id.clone(),
        }
    });

    Ok(json!({
        "id": p.server.id,
        "space_id": p.server.space_id,
        "server_id": p.server.server_id,
    }))
}

async fn servers_authenticate(
    state: &ControlState,
    p: ServersAuthenticateParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let installed = find_installed(state, space, &p.server_id).await?;
    let definition = installed.get_definition().ok_or_else(|| {
        ApiError::invalid(format!("server {} has no cached definition", p.server_id))
    })?;

    let key = ServerKey::new(space, p.server_id.clone());

    // A flow is already pending (the user clicked Connect again): hand back
    // its URL instead of starting a second flow, which the OAuth manager
    // refuses and which would flip the server to `error`.
    if state
        .server_manager
        .is_status(&key, ConnectionStatus::Authenticating)
        .await
    {
        if let Some(auth_url) = state.server_manager.get_auth_url(&key).await {
            state.server_manager.update_browser_opened(&key).await;
            return Ok(serde_json::to_value(AuthUrlResponse {
                server_id: p.server_id,
                space_id: space.to_string(),
                authorization_url: auth_url,
            })
            .expect("AuthUrlResponse is serializable"));
        }
    }

    state.server_manager.set_connecting(&key).await;
    let transport = resolve_transport_config(
        &definition.transport,
        &installed,
        Some(state.runtime.repositories.credential_profile.as_ref()),
        Some(state.runtime.data_dir.as_path()),
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    // auto_reconnect = false so the pool actually starts the OAuth flow.
    let ctx = ConnectionContext::new(space, p.server_id.clone(), transport);

    match state.pool_service.connect_server(&ctx).await {
        ConnectionResult::OAuthRequired { auth_url } => {
            state
                .server_manager
                .set_authenticating(&key, auth_url.clone())
                .await;
            Ok(serde_json::to_value(AuthUrlResponse {
                server_id: p.server_id,
                space_id: space.to_string(),
                authorization_url: auth_url,
            })
            .expect("AuthUrlResponse is serializable"))
        }
        ConnectionResult::Connected { features, .. } => {
            state.server_manager.set_connected(&key, features).await;
            Err(ApiError::conflict(format!(
                "server {} connected without OAuth; nothing to authenticate",
                p.server_id
            )))
        }
        ConnectionResult::Failed { error } => {
            state.server_manager.set_error(&key, error.clone()).await;
            Err(ApiError::conflict(error))
        }
    }
}

async fn mark_unavailable(state: &ControlState, space: Uuid, server_id: &str) {
    if let Err(e) = state
        .feature_service
        .mark_unavailable(&space.to_string(), server_id)
        .await
    {
        warn!(error = %e, "[control] failed to mark features unavailable");
    }
}

// =============================================================================
// Workspace bindings
// =============================================================================

async fn workspaces_list(
    state: &ControlState,
    p: WorkspacesListParams,
) -> Result<serde_json::Value, ApiError> {
    let bindings = match p.space_id {
        Some(raw) => {
            let space = resolve_space(state, Some(&raw)).await?;
            state
                .runtime
                .repositories
                .workspace_binding
                .list_for_space(&space)
                .await?
        }
        None => state.runtime.repositories.workspace_binding.list().await?,
    };
    Ok(serde_json::to_value(bindings).expect("WorkspaceBinding is serializable"))
}

async fn workspaces_bind(
    state: &ControlState,
    p: WorkspacesBindParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, Some(&p.space_id)).await?;
    validate_feature_set_ids(state, &p.feature_set_ids).await?;

    let binding_type = match p.binding_type.as_deref() {
        None | Some("path") => mcpmux_core::BindingType::Path,
        Some("id") => mcpmux_core::BindingType::Id,
        Some(other) => {
            return Err(ApiError::invalid(format!(
                "binding_type must be 'path' or 'id', got '{other}'"
            )))
        }
    };

    let workspace_root = match binding_type {
        mcpmux_core::BindingType::Path => match mcpmux_core::validate_workspace_root(&p.path) {
            mcpmux_core::WorkspaceRootValidation::Ok { normalized } => normalized,
            mcpmux_core::WorkspaceRootValidation::Empty => {
                return Err(ApiError::invalid("path is empty"))
            }
            mcpmux_core::WorkspaceRootValidation::Invalid { reason } => {
                return Err(ApiError::invalid(reason))
            }
        },
        mcpmux_core::BindingType::Id => p.path.clone(),
    };

    let now = chrono::Utc::now();
    let repo = &state.runtime.repositories.workspace_binding;
    let same_root = repo
        .list()
        .await?
        .into_iter()
        .find(|b| b.binding_type == binding_type && b.workspace_root == workspace_root);

    // With an id, the row with that id is the one to write: it is updated in
    // place even when its root changes, so an edit never goes through an
    // unbind that could lose the binding. Without one, the binding with the
    // same root is updated (the operator CLI's upsert).
    let (existing, new_id) = match p.id.as_deref() {
        Some(raw) => {
            let id = parse_uuid_param(raw, "binding id")?;
            let by_id = repo.get(&id).await?;
            if let Some(other) = same_root.as_ref().filter(|b| b.id != id) {
                return Err(ApiError::conflict(format!(
                    "{} is already bound by binding {}",
                    workspace_root, other.id
                )));
            }
            (by_id, id)
        }
        None => {
            let id = same_root
                .as_ref()
                .map(|b| b.id)
                .unwrap_or_else(Uuid::new_v4);
            (same_root, id)
        }
    };

    let binding = WorkspaceBinding {
        id: new_id,
        workspace_root: workspace_root.clone(),
        binding_type,
        space_id: space,
        feature_set_ids: p.feature_set_ids,
        created_at: existing.as_ref().map(|b| b.created_at).unwrap_or(now),
        updated_at: now,
    };

    if existing.is_some() {
        state
            .runtime
            .repositories
            .workspace_binding
            .update(&binding)
            .await?;
    } else {
        state
            .runtime
            .repositories
            .workspace_binding
            .create(&binding)
            .await?;
    }

    // A binding that moved to another root (or Space) changes the routing of
    // the old one too.
    if let Some(old) = existing.as_ref().filter(|old| {
        old.workspace_root != binding.workspace_root || old.space_id != binding.space_id
    }) {
        state.emit(DomainEvent::WorkspaceBindingChanged {
            space_id: old.space_id,
            workspace_root: old.workspace_root.clone(),
        });
    }
    state.emit(DomainEvent::WorkspaceBindingChanged {
        space_id: space,
        workspace_root,
    });
    Ok(serde_json::to_value(binding).expect("WorkspaceBinding is serializable"))
}

async fn workspaces_unbind(
    state: &ControlState,
    p: WorkspacesUnbindParams,
) -> Result<serde_json::Value, ApiError> {
    let id = Uuid::parse_str(&p.id).map_err(|e| ApiError::invalid(e.to_string()))?;
    let binding = state
        .runtime
        .repositories
        .workspace_binding
        .get(&id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("binding {} not found", p.id)))?;
    state
        .runtime
        .repositories
        .workspace_binding
        .delete(&id)
        .await?;
    state.emit(DomainEvent::WorkspaceBindingChanged {
        space_id: binding.space_id,
        workspace_root: binding.workspace_root,
    });
    Ok(json!({"deleted": p.id}))
}

// =============================================================================
// Inbound clients
// =============================================================================

async fn clients_list(
    state: &ControlState,
    _p: ClientsListParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = state.inbound_client_repo();
    let mut out = Vec::new();
    for client in repo.list_clients().await? {
        let locked_space_id = repo.get_locked_space(&client.client_id).await?;
        out.push(json!({
            "id": client.client_id,
            "name": client.client_name,
            "type": client.software_id,
            "approved": client.approved,
            "locked_space_id": locked_space_id,
            "created_at": client.created_at,
            "last_seen": client.last_seen,
        }));
    }
    Ok(serde_json::Value::Array(out))
}

async fn clients_create(
    state: &ControlState,
    p: ClientsCreateParams,
) -> Result<serde_json::Value, ApiError> {
    let name = p.name.trim();
    if name.is_empty() {
        return Err(ApiError::invalid("name is required"));
    }

    let repo = state.inbound_client_repo();
    let now = chrono::Utc::now().to_rfc3339();
    let client_id = format!("mcp_{}", &Uuid::new_v4().simple().to_string()[..8]);
    let client = InboundClient {
        client_id: client_id.clone(),
        registration_type: RegistrationType::Preregistered,
        client_name: name.to_string(),
        client_alias: None,
        redirect_uris: vec![],
        grant_types: vec![],
        response_types: vec![],
        token_endpoint_auth_method: "none".to_string(),
        scope: None,
        approved: true,
        logo_uri: None,
        client_uri: None,
        software_id: Some(p.client_type.clone()),
        software_version: None,
        metadata_url: None,
        metadata_cached_at: None,
        metadata_cache_ttl: None,
        last_seen: None,
        created_at: now.clone(),
        updated_at: now,
        reports_roots: false,
        roots_capability_known: false,
    };
    repo.save_client(&client).await?;

    let (key_id, plaintext, key_prefix) = generate_api_key();
    repo.create_api_key(&key_id, &client_id, &plaintext, &key_prefix, None, None)
        .await?;

    // Map the client to the default Space's Starter so it routes out of the
    // box; a failure here must not undo the registration.
    if let Err(e) = auto_map_client(state, &client_id).await {
        warn!(error = %e, "[control] auto-map for {client_id} failed (non-fatal)");
    }

    state.emit(DomainEvent::ClientRegistered {
        client_id: client_id.clone(),
        client_name: name.to_string(),
        registration_type: Some("api_key".to_string()),
    });

    // The API key is shown exactly once; only its SHA-256 hash is stored.
    Ok(json!({
        "id": client_id,
        "name": name,
        "type": p.client_type,
        "api_key": plaintext,
        "key_prefix": key_prefix,
    }))
}

async fn clients_delete(
    state: &ControlState,
    p: ClientsDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = state.inbound_client_repo();
    let deleted = repo.delete_client(&p.id).await?;
    if !deleted {
        return Err(ApiError::not_found(format!("client {} not found", p.id)));
    }

    // Remove the `<client_id> → Starter` id binding `clients create` added,
    // as the desktop does: otherwise it lingers in `workspaces list`, and a
    // future client reusing the id would inherit its routing.
    let bindings = &state.runtime.repositories.workspace_binding;
    match bindings.find_by_id_key(&p.id).await {
        Ok(Some(binding)) => match bindings.delete(&binding.id).await {
            Ok(()) => state.emit(DomainEvent::WorkspaceBindingChanged {
                space_id: binding.space_id,
                workspace_root: binding.workspace_root,
            }),
            Err(e) => warn!(error = %e, "[control] failed to remove the id binding for {}", p.id),
        },
        Ok(None) => {}
        Err(e) => warn!(error = %e, "[control] failed to look up the id binding for {}", p.id),
    }

    state.emit(DomainEvent::ClientDeleted {
        client_id: p.id.clone(),
    });
    Ok(json!({"deleted": p.id}))
}

/// Generate a strong API key: `mcpk_` + 256 bits of UUID randomness. Returns
/// `(key_id, plaintext, key_prefix)`; only the hash is ever stored.
fn generate_api_key() -> (String, String, String) {
    let key_id = Uuid::new_v4().to_string();
    let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let plaintext = format!("mcpk_{secret}");
    let key_prefix: String = plaintext.chars().take(13).collect();
    (key_id, plaintext, key_prefix)
}

/// Auto-create a clientId-keyed `id` mapping to the default Space's Starter so
/// a freshly-registered client routes somewhere sensible.
async fn auto_map_client(state: &ControlState, client_id: &str) -> anyhow::Result<()> {
    let space = state
        .runtime
        .repositories
        .space
        .get_default()
        .await?
        .ok_or_else(|| anyhow::anyhow!("no default Space configured"))?;
    let starter = state
        .runtime
        .repositories
        .feature_set
        .get_starter_for_space(&space.id.to_string())
        .await?
        .ok_or_else(|| anyhow::anyhow!("Space has no Starter FeatureSet"))?;
    let binding = WorkspaceBinding::new_id(client_id.to_string(), space.id, vec![starter.id]);
    state
        .runtime
        .repositories
        .workspace_binding
        .create(&binding)
        .await?;
    Ok(())
}

// =============================================================================
// Logs
// =============================================================================

/// Refuse a server id that could name a path outside its log directory.
fn check_log_server_id(server_id: &str) -> Result<(), ApiError> {
    if server_id.trim().is_empty()
        || server_id.contains('/')
        || server_id.contains('\\')
        || server_id.contains("..")
        || server_id.contains('\0')
    {
        return Err(ApiError::invalid("invalid server_id for log lookup"));
    }
    Ok(())
}

async fn logs_list(state: &ControlState, p: LogsListParams) -> Result<serde_json::Value, ApiError> {
    check_log_server_id(&p.server_id)?;
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let level = match p.level.as_deref() {
        Some(raw) => Some(
            LogLevel::parse(raw)
                .ok_or_else(|| ApiError::invalid(format!("unknown log level '{raw}'")))?,
        ),
        None => None,
    };
    let logs = state
        .runtime
        .server_log_manager
        .read_logs(
            &space.to_string(),
            &p.server_id,
            p.limit.unwrap_or(100),
            level,
        )
        .await?;
    Ok(serde_json::to_value(logs).expect("ServerLog is serializable"))
}

/// Delete a server's logs through this daemon's log manager, which closes
/// the writer it holds first. A running server's next line starts a new file.
async fn logs_clear(
    state: &ControlState,
    p: LogsClearParams,
) -> Result<serde_json::Value, ApiError> {
    check_log_server_id(&p.server_id)?;
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    state
        .runtime
        .server_log_manager
        .clear_logs(&space.to_string(), &p.server_id)
        .await?;
    Ok(json!({"cleared": true, "server_id": p.server_id}))
}

// =============================================================================
// Config export / validate
// =============================================================================

fn parse_config_format(raw: &str) -> Result<ConfigFormat, ApiError> {
    match raw.to_lowercase().as_str() {
        "cursor" => Ok(ConfigFormat::Cursor),
        "vscode" | "vscode-continue" | "continue" => Ok(ConfigFormat::VsCodeContinue),
        "claude" | "claude-desktop" => Ok(ConfigFormat::ClaudeDesktop),
        other => Err(ApiError::invalid(format!("unknown format '{other}'"))),
    }
}

fn format_name(format: ConfigFormat) -> &'static str {
    match format {
        ConfigFormat::Cursor => "cursor",
        ConfigFormat::VsCodeContinue => "vscode",
        ConfigFormat::ClaudeDesktop => "claude",
    }
}

fn resolve_placeholders(template: &str, values: &HashMap<String, String>) -> String {
    let mut result = template.to_string();
    for (key, value) in values {
        result = result.replace(&format!("${{input:{key}}}"), value);
    }
    result
}

/// Stand-in for a value left out of an export.
const REDACTED: &str = "<redacted>";

/// The server's runnable transport. Without `include_secrets`, `${input:…}`
/// placeholders stay unresolved, literal env/header values become
/// placeholders too, and env/header/argument overrides are replaced with
/// [`REDACTED`], so the export holds no stored secret.
fn resolved_server(
    installed: &mcpmux_core::InstalledServer,
    profile: Option<&mcpmux_core::CredentialProfile>,
    include_secrets: bool,
) -> Option<ResolvedServer> {
    let definition = installed.get_definition()?;
    let merged_values = if include_secrets {
        combine_profile_inputs(installed, profile)
    } else {
        HashMap::new()
    };
    let values = &merged_values;
    let definition_value = |key: &str, value: &str| {
        if include_secrets {
            resolve_placeholders(value, values)
        } else {
            as_input_placeholder(key, value)
        }
    };
    let overrides = |map: &HashMap<String, String>| -> HashMap<String, String> {
        map.iter()
            .map(|(k, v)| {
                let v = if include_secrets {
                    v.clone()
                } else {
                    REDACTED.to_string()
                };
                (k.clone(), v)
            })
            .collect()
    };
    let transport = match &definition.transport {
        TransportConfig::Stdio {
            command, args, env, ..
        } => {
            let mut resolved_env: HashMap<String, String> = env
                .iter()
                .map(|(k, v)| (k.clone(), definition_value(k, v)))
                .collect();
            resolved_env.extend(overrides(&installed.env_overrides));

            let mut resolved_args: Vec<String> = args
                .iter()
                .map(|a| resolve_placeholders(a, values))
                .collect();
            resolved_args.extend(installed.args_append.iter().map(|a| {
                if include_secrets {
                    a.clone()
                } else {
                    REDACTED.to_string()
                }
            }));

            ResolvedTransport::Stdio {
                command: resolve_placeholders(command, values),
                args: resolved_args,
                env: resolved_env,
            }
        }
        TransportConfig::Http { url, headers, .. } => {
            let mut resolved_headers: HashMap<String, String> = headers
                .iter()
                .map(|(k, v)| (k.clone(), definition_value(k, v)))
                .collect();
            resolved_headers.extend(overrides(&installed.extra_headers));
            ResolvedTransport::Http {
                url: resolve_placeholders(url, values),
                headers: resolved_headers,
            }
        }
    };
    Some(ResolvedServer {
        server_id: installed.server_id.clone(),
        transport,
    })
}

async fn config_export(
    state: &ControlState,
    p: ConfigExportParams,
) -> Result<serde_json::Value, ApiError> {
    let format = parse_config_format(&p.format)?;
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let installed = find_installed(state, space, &p.server_id).await?;
    if !installed.enabled {
        return Err(ApiError::conflict(format!(
            "server {} is disabled; enable it before exporting",
            p.server_id
        )));
    }
    let profile = if p.include_secrets {
        resolve_linked_profile(
            &installed,
            Some(state.runtime.repositories.credential_profile.as_ref()),
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        None
    };
    let resolved =
        resolved_server(&installed, profile.as_ref(), p.include_secrets).ok_or_else(|| {
            ApiError::invalid(format!("server {} has no cached definition", p.server_id))
        })?;
    let content = ConfigExporter::new()
        .export_json(format, std::slice::from_ref(&resolved))
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(serde_json::to_value(ConfigExportResponse {
        format: format_name(format).to_string(),
        server_id: p.server_id,
        content,
    })
    .expect("ConfigExportResponse is serializable"))
}

/// `${input:ID}` for a literal env/header value of a single-server export,
/// with an input id derived from its key (`X-Api-Key` → `X_API_KEY`); empty
/// values and values that already reference inputs are kept. (Whole-Space
/// exports name inputs with the import's own pass instead.)
fn as_input_placeholder(key: &str, value: &str) -> String {
    if value.is_empty() || value.contains("${input:") {
        return value.to_string();
    }
    format!("${{input:{}}}", mcpmux_core::input_id_for_name(key))
}

/// Export every server installed in a Space as a portable `mcpServers`
/// document. Mirrors the user-space config format so it round-trips through
/// `config import`. Credentials are NOT included: literal env and header
/// values become `${input:…}` placeholders.
async fn config_export_space(
    state: &ControlState,
    p: ConfigExportSpaceParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let installed = state
        .runtime
        .repositories
        .installed_server
        .list_for_space(&space.to_string())
        .await?;

    let mut servers = serde_json::Map::new();
    for server in &installed {
        let Some(definition) = server.get_definition() else {
            continue;
        };
        let mut entry = match &definition.transport {
            TransportConfig::Stdio {
                command, args, env, ..
            } => {
                let mut entry = serde_json::Map::new();
                entry.insert("command".into(), json!(command));
                if !args.is_empty() {
                    entry.insert("args".into(), json!(args));
                }
                if !env.is_empty() {
                    entry.insert("env".into(), json!(env));
                }
                entry
            }
            TransportConfig::Http { url, headers, .. } => {
                let mut entry = serde_json::Map::new();
                entry.insert("url".into(), json!(url));
                if !headers.is_empty() {
                    entry.insert("headers".into(), json!(headers));
                }
                entry
            }
        };
        entry.insert("name".into(), json!(definition.name));
        if let Some(alias) = &definition.alias {
            entry.insert("alias".into(), json!(alias));
        }
        servers.insert(definition.id.clone(), serde_json::Value::Object(entry));
    }

    let count = servers.len();
    let mut document = json!({ "mcpServers": servers });
    // Literal env and header values become `${input:…}` placeholders, named
    // exactly as an import names them (with the same collision suffixes);
    // the values themselves are dropped.
    let _ = mcpmux_core::move_literal_values_to_inputs(&mut document);
    let content =
        serde_json::to_string_pretty(&document).map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(serde_json::to_value(ConfigExportSpaceResponse {
        space_id: space.to_string(),
        content,
        server_count: count,
    })
    .expect("ConfigExportSpaceResponse is serializable"))
}

/// Import an `mcpServers` document into a Space via the core user-space sync
/// service (3-way diff, auto-enable). Writes a backup of the space file first.
async fn config_import(
    state: &ControlState,
    p: ConfigImportParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let path = PathBuf::from(&p.file);
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| ApiError::invalid(format!("cannot read {}: {e}", p.file)))?;
    // Reject malformed input before touching storage.
    let mut parsed: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| ApiError::invalid(format!("{} is not valid JSON: {e}", p.file)))?;
    let servers = parsed
        .get("mcpServers")
        .and_then(|v| v.as_object())
        .ok_or_else(|| ApiError::invalid("file must contain an 'mcpServers' object"))?;
    if servers.is_empty() {
        return Err(ApiError::invalid(
            "'mcpServers' is empty; nothing to import",
        ));
    }
    // What each entry would run, for the confirmation the CLI shows.
    let launches: std::collections::BTreeMap<String, String> = servers
        .iter()
        .map(|(key, entry)| {
            let launch = if let Some(url) = entry.get("url").and_then(|v| v.as_str()) {
                url.to_string()
            } else {
                let command = entry.get("command").and_then(|v| v.as_str()).unwrap_or("?");
                let args = entry
                    .get("args")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .map(|v| {
                                v.as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| v.to_string())
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let line = std::iter::once(command.to_string())
                    .chain(args)
                    .collect::<Vec<_>>()
                    .join(" ");
                // The env changes what runs too (LD_PRELOAD, NODE_OPTIONS,
                // PATH, ...): name the variables, never their values.
                let mut env: Vec<&str> = entry
                    .get("env")
                    .and_then(|v| v.as_object())
                    .map(|env| env.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                env.sort_unstable();
                if env.is_empty() {
                    line
                } else {
                    format!("{line}  [env: {}]", env.join(", "))
                }
            };
            (key.clone(), launch)
        })
        .collect();

    // Literal env and header values (API keys, tokens) go into the servers'
    // encrypted inputs; the Space file gets `${input:ID}` placeholders.
    let moved = mcpmux_core::move_literal_values_to_inputs(&mut parsed);
    let content = if moved.is_empty() {
        raw
    } else {
        let mut content =
            serde_json::to_string_pretty(&parsed).expect("a parsed document serializes");
        content.push('\n');
        content
    };
    let stored_as_inputs: std::collections::BTreeMap<String, Vec<String>> = moved
        .iter()
        .map(|m| (m.key.clone(), m.values.keys().cloned().collect()))
        .collect();

    let space_config =
        mcpmux_core::get_space_config_path(&state.runtime.spaces_dir, &space.to_string())
            .map_err(|e| ApiError::invalid(e.to_string()))?;
    let sync = mcpmux_core::application::UserSpaceSyncService::new(
        state.runtime.repositories.installed_server.clone(),
    );

    // From the plan to the sync, no other edit of the Space file (this
    // daemon's or an attached desktop's) may interleave.
    let _space_guard = lock_space_files(state).await?;

    // Diff the document against what is installed from the Space file today
    // without writing anything. This is the dry-run answer, and it also
    // rejects a document the sync would refuse (e.g. two keys normalizing to
    // one server id) before the Space file is touched.
    let plan = sync
        .plan_from_content(&space.to_string(), &space_config, &content)
        .await
        .map_err(|e| ApiError::invalid(format!("{e:#}")))?;
    if p.dry_run {
        return Ok(serde_json::to_value(ConfigImportResponse {
            space_id: space.to_string(),
            dry_run: true,
            added: plan.added,
            updated: plan.updated,
            removed: plan.removed,
            backup: None,
            launches,
            stored_as_inputs,
        })
        .expect("ConfigImportResponse is serializable"));
    }

    // Back up the Space's live config file (if any), then replace it with the
    // imported document and sync through the same path the desktop uses.
    let backup = if space_config.is_file() {
        let bak = space_config.with_extension("json.mcpmux-bak");
        std::fs::copy(&space_config, &bak)
            .map_err(|e| ApiError::internal(format!("backup failed: {e}")))?;
        Some(bak)
    } else {
        None
    };
    std::fs::write(&space_config, &content)
        .map_err(|e| ApiError::internal(format!("cannot write {}: {e}", space_config.display())))?;

    let result = match sync.sync_from_file(&space.to_string(), &space_config).await {
        Ok(result) => result,
        Err(e) => {
            undo_import(&sync, &space.to_string(), &space_config, backup.as_deref()).await;
            return Err(ApiError::invalid(format!("{e:#}")));
        }
    };

    if let Err(e) = store_moved_inputs(state, space, &moved).await {
        // Undo the import: the servers would otherwise run with
        // unresolved placeholders.
        undo_import(&sync, &space.to_string(), &space_config, backup.as_deref()).await;
        return Err(e);
    }

    Ok(serde_json::to_value(ConfigImportResponse {
        space_id: space.to_string(),
        dry_run: false,
        added: result.added,
        updated: result.updated,
        removed: result.removed,
        backup: backup.map(|bak| bak.to_string_lossy().to_string()),
        launches,
        stored_as_inputs,
    })
    .expect("ConfigImportResponse is serializable"))
}

/// Put a Space back as it was before an import: restore the previous Space
/// file and sync it, or, when there was none, remove the file and every
/// server installed from it.
async fn undo_import(
    sync: &mcpmux_core::application::UserSpaceSyncService,
    space_id: &str,
    space_config: &std::path::Path,
    backup: Option<&std::path::Path>,
) {
    let result = match backup {
        Some(bak) => match std::fs::copy(bak, space_config) {
            Ok(_) => sync
                .sync_from_file(space_id, space_config)
                .await
                .map(|_| ()),
            Err(e) => Err(e.into()),
        },
        None => {
            if let Err(e) = std::fs::remove_file(space_config) {
                warn!(error = %e, path = %space_config.display(),
                    "[control] failed to remove the Space file after a failed import");
            }
            sync.remove_all_from_file(space_config).await.map(|_| ())
        }
    };
    if let Err(e) = result {
        warn!(error = %e, path = %space_config.display(),
            "[control] failed to undo a failed import");
    }
}

/// Store values taken out of an imported document as the servers' inputs,
/// keeping inputs they already have.
async fn store_moved_inputs(
    state: &ControlState,
    space: Uuid,
    moved: &[mcpmux_core::MovedInputValues],
) -> Result<(), ApiError> {
    for m in moved {
        let installed = find_installed(state, space, &m.server_id).await?;
        let mut inputs = installed.input_values;
        inputs.extend(m.values.clone());
        state
            .server_app_service()
            .update_config(space, &m.server_id, inputs, None, None, None, None)
            .await?;
    }
    Ok(())
}

async fn config_validate(p: ConfigValidateParams) -> Result<serde_json::Value, ApiError> {
    let path = PathBuf::from(&p.file);
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| ApiError::invalid(format!("cannot read {}: {e}", p.file)))?;
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| ApiError::invalid(format!("{} is not valid JSON: {e}", p.file)))?;

    let mut warnings = Vec::new();
    let obj = match value.as_object() {
        Some(obj) => obj,
        None => {
            return Ok(serde_json::to_value(ConfigValidateResponse {
                valid: false,
                servers: Vec::new(),
                warnings: vec!["root is not a JSON object".to_string()],
            })
            .expect("ConfigValidateResponse is serializable"))
        }
    };

    // Accept any of the known server-map keys; the file may target any client.
    let mut servers = Vec::new();
    for key in ["mcpServers", "servers", "mcp", "context_servers"] {
        if let Some(map) = obj.get(key).and_then(|v| v.as_object()) {
            servers.extend(map.keys().cloned());
        }
    }
    if servers.is_empty() {
        warnings.push("no MCP servers found under mcpServers/servers/mcp/context_servers".into());
    }
    servers.sort();
    servers.dedup();

    Ok(serde_json::to_value(ConfigValidateResponse {
        valid: !servers.is_empty(),
        servers,
        warnings,
    })
    .expect("ConfigValidateResponse is serializable"))
}

// =============================================================================
// Workspace config snippet
// =============================================================================

async fn workspace_config(
    state: &ControlState,
    p: WorkspaceConfigParams,
) -> Result<serde_json::Value, ApiError> {
    let spec = mcpmux_core::find_client(&p.client).ok_or_else(|| {
        let supported: Vec<&str> = mcpmux_core::CLIENTS.iter().map(|c| c.id).collect();
        ApiError::invalid(format!(
            "unknown client '{}'; supported: {}",
            p.client,
            supported.join(", ")
        ))
    })?;
    let normalized = match mcpmux_core::validate_workspace_root(&p.path) {
        mcpmux_core::WorkspaceRootValidation::Ok { normalized } => normalized,
        mcpmux_core::WorkspaceRootValidation::Empty => {
            return Err(ApiError::invalid("path is empty"))
        }
        mcpmux_core::WorkspaceRootValidation::Invalid { reason } => {
            return Err(ApiError::invalid(reason))
        }
    };
    let mcp_url = format!("{}/mcp", state.gateway_origin.trim_end_matches('/'));
    let content = mcpmux_core::snippet(spec, &mcp_url, &normalized).map_err(ApiError::internal)?;

    Ok(serde_json::to_value(WorkspaceConfigResponse {
        path: normalized,
        client: spec.id.to_string(),
        content,
    })
    .expect("WorkspaceConfigResponse is serializable"))
}

// =============================================================================
// Gateway port management
// =============================================================================

async fn port_get(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    let persisted = state
        .runtime
        .gateway_port_service
        .load_persisted_port()
        .await;
    Ok(serde_json::to_value(PortResponse {
        persisted_port: persisted,
        active_port: state.port,
        default_port: mcpmux_core::DEFAULT_GATEWAY_PORT,
    })
    .expect("PortResponse is serializable"))
}

async fn port_set(state: &ControlState, p: PortSetParams) -> Result<serde_json::Value, ApiError> {
    if p.port == 0 {
        return Err(ApiError::invalid("port must be between 1 and 65535"));
    }
    state
        .runtime
        .gateway_port_service
        .save_port(p.port)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(serde_json::to_value(PortResponse {
        persisted_port: Some(p.port),
        active_port: state.port,
        default_port: mcpmux_core::DEFAULT_GATEWAY_PORT,
    })
    .expect("PortResponse is serializable"))
}

async fn port_clear(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    state
        .runtime
        .gateway_port_service
        .clear_persisted_port()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(serde_json::to_value(PortResponse {
        persisted_port: None,
        active_port: state.port,
        default_port: mcpmux_core::DEFAULT_GATEWAY_PORT,
    })
    .expect("PortResponse is serializable"))
}

// =============================================================================
// Application settings
// =============================================================================

/// Read one application setting by key.
async fn settings_get(
    state: &ControlState,
    p: SettingsGetParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = &state.runtime.repositories.app_settings;
    let value = repo
        .get(&p.key)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"key": p.key, "value": value}))
}

/// Write one application setting.
async fn settings_set(
    state: &ControlState,
    p: SettingsSetParams,
) -> Result<serde_json::Value, ApiError> {
    state
        .runtime
        .repositories
        .app_settings
        .set(&p.key, &p.value)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"key": p.key}))
}

/// Remove one application setting.
async fn settings_delete(
    state: &ControlState,
    p: SettingsDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    state
        .runtime
        .repositories
        .app_settings
        .delete(&p.key)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"key": p.key}))
}

/// List the application settings, optionally filtered by a key prefix.
async fn settings_list(
    state: &ControlState,
    p: SettingsListParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = &state.runtime.repositories.app_settings;
    let entries = match p.prefix.as_deref() {
        Some(prefix) => repo
            .list_by_prefix(prefix)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?,
        None => repo
            .list()
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?,
    };
    Ok(json!(entries))
}

// =============================================================================
// Credentials and credential profiles
// =============================================================================

/// Parse a credential type coming from the wire.
fn parse_credential_type(raw: &str) -> Result<CredentialType, ApiError> {
    CredentialType::parse(raw)
        .ok_or_else(|| ApiError::invalid(format!("unknown credential type '{raw}'")))
}

/// Parse a UUID coming from the wire.
fn parse_uuid_param(raw: &str, what: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|e| ApiError::invalid(format!("invalid {what} '{raw}': {e}")))
}

/// Convert a domain credential into its wire form for a read.
///
/// OAuth tokens never leave the daemon: the daemon runs every OAuth flow and
/// every connection, so no client needs a token value, and a refresh token
/// handed to any same-user process would outlive the session. Reads carry the
/// metadata (type, expiry, scope) with an empty `value`.
fn credential_to_wire(credential: &Credential) -> CredentialWire {
    CredentialWire {
        space_id: credential.space_id.to_string(),
        server_id: credential.server_id.clone(),
        credential_type: credential.credential_type.as_str().to_string(),
        value: String::new(),
        expires_at: credential.expires_at,
        token_type: credential.token_type.clone(),
        scope: credential.scope.clone(),
        created_at: Some(credential.created_at),
        updated_at: Some(credential.updated_at),
        last_used: credential.last_used,
    }
}

/// List the credentials of a Space, or of one (Space, server) pair.
async fn credentials_list(
    state: &ControlState,
    p: CredentialsListParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = &state.runtime.repositories.credential;
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    let rows = match p.server_id.as_deref() {
        Some(server_id) => repo
            .get_all(&space_id, server_id)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?,
        None => repo
            .list_for_space(&space_id)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?,
    };
    let credentials: Vec<CredentialWire> = rows.iter().map(credential_to_wire).collect();
    Ok(serde_json::to_value(CredentialWireList { credentials })
        .expect("CredentialWire is serializable"))
}

/// Read one credential.
async fn credentials_get(
    state: &ControlState,
    p: CredentialsGetParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    let credential_type = parse_credential_type(&p.credential_type)?;
    let credential = state
        .runtime
        .repositories
        .credential
        .get(&space_id, &p.server_id, &credential_type)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({
        "credential": credential.as_ref().map(credential_to_wire),
    }))
}

/// Write one credential.
async fn credentials_save(
    state: &ControlState,
    p: CredentialsSaveParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.credential.space_id, "space id")?;
    let credential_type = parse_credential_type(&p.credential.credential_type)?;
    // Reads redact the value, so an empty one is a read echoed back: storing
    // it would wipe the real token.
    if p.credential.value.is_empty() {
        return Err(ApiError::invalid(
            "credential value is empty; reads are redacted and cannot be saved back",
        ));
    }
    let now = chrono::Utc::now();
    let credential = Credential {
        space_id,
        server_id: p.credential.server_id.clone(),
        credential_type,
        value: p.credential.value.clone(),
        expires_at: p.credential.expires_at,
        token_type: p.credential.token_type.clone(),
        scope: p.credential.scope.clone(),
        created_at: p.credential.created_at.unwrap_or(now),
        updated_at: p.credential.updated_at.unwrap_or(now),
        last_used: p.credential.last_used,
    };
    state
        .runtime
        .repositories
        .credential
        .save(&credential)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"saved": true}))
}

/// Remove one credential by type.
async fn credentials_delete(
    state: &ControlState,
    p: CredentialsDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    let credential_type = parse_credential_type(&p.credential_type)?;
    state
        .runtime
        .repositories
        .credential
        .delete(&space_id, &p.server_id, &credential_type)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"deleted": true}))
}

/// Remove every credential of a (Space, server) pair.
async fn credentials_delete_all(
    state: &ControlState,
    p: CredentialsDeleteAllParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    state
        .runtime
        .repositories
        .credential
        .delete_all(&space_id, &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"deleted": true}))
}

/// Drop the OAuth tokens but keep the client registration.
async fn credentials_clear_tokens(
    state: &ControlState,
    p: CredentialsClearTokensParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    let cleared = state
        .runtime
        .repositories
        .credential
        .clear_tokens(&space_id, &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"cleared": cleared}))
}

/// List the credential profiles, optionally filtered by server id.
///
/// The listing returns summaries, never the secret values: a profile listing
/// is what an operator prints, and it must not leak secrets.
async fn credential_profiles_list(
    state: &ControlState,
    p: CredentialProfilesListParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = &state.runtime.repositories.credential_profile;
    let summaries = match p.server_id.as_deref() {
        Some(server_id) => repo
            .list_summaries_for_server(server_id)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?,
        None => repo
            .list_summaries()
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?,
    };
    Ok(serde_json::to_value(summaries).expect("CredentialProfileSummary is serializable"))
}

/// Read one credential profile, including its values.
async fn credential_profiles_get(
    state: &ControlState,
    p: CredentialProfilesGetParams,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid_param(&p.id, "credential profile id")?;
    let profile = state
        .runtime
        .repositories
        .credential_profile
        .get(&id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map(|mut profile| {
            // Every profile value is a secret: that is what profiles hold.
            for value in profile.values.values_mut() {
                if !value.is_empty() {
                    *value = REDACTED_SECRET.to_string();
                }
            }
            profile
        });
    Ok(json!({"profile": profile}))
}

/// Write one credential profile, then apply it to the servers linked to it.
///
/// A rotated or revoked secret must take effect now, not at the next daemon
/// restart: every enabled linked server is reconnected with the new values,
/// or taken down when a required key is gone.
async fn credential_profiles_save(
    state: &Arc<ControlState>,
    mut p: CredentialProfilesSaveParams,
) -> Result<serde_json::Value, ApiError> {
    let stored = state
        .runtime
        .repositories
        .credential_profile
        .get(&p.profile.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    restore_redacted(
        &mut p.profile.values,
        stored.as_ref().map(|s| &s.values),
        "credential profile value",
    )?;
    state
        .runtime
        .repositories
        .credential_profile
        .save(&p.profile)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let linked = servers_linked_to_profile(state, &p.profile.id).await?;
    state.profile_changes.push(state, linked);
    Ok(json!({"saved": true}))
}

/// The installed servers that link to a credential profile.
async fn servers_linked_to_profile(
    state: &ControlState,
    profile_id: &Uuid,
) -> Result<Vec<mcpmux_core::InstalledServer>, ApiError> {
    Ok(state
        .runtime
        .repositories
        .installed_server
        .list()
        .await?
        .into_iter()
        .filter(|s| s.credential_profile_id.as_ref() == Some(profile_id))
        .collect())
}

/// Re-apply a server's credentials after its linked profile changed, as the
/// desktop's `reconnect_linked_server` does locally: drop the running
/// instance, then reconnect it with the current values, or take it down when
/// a required input no longer resolves.
async fn apply_profile_change(state: &ControlState, queued: &mcpmux_core::InstalledServer) {
    let Ok(space) = Uuid::parse_str(&queued.space_id) else {
        return;
    };
    // The queue can run minutes behind (each reconnect may wait for a cold
    // server), so act on the row as it is now: a server the user disabled or
    // removed meanwhile must stay that way.
    let installed = match state
        .runtime
        .repositories
        .installed_server
        .get(&queued.id)
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => {
            warn!(error = %e, server_id = %queued.server_id, "[control] cannot read a server to apply its credential profile change");
            return;
        }
    };
    let installed = &installed;
    state.emit(DomainEvent::ServerConfigUpdated {
        space_id: space,
        server_id: installed.server_id.clone(),
    });
    // Drop the instance first, whatever the row says now: it still holds the
    // old values, and a server disabled meanwhile must not keep them either.
    let key = ServerKey::new(space, installed.server_id.clone());
    state
        .pool_service
        .remove_instance(space, &installed.server_id);
    state
        .pool_service
        .oauth_manager()
        .cancel_flow_for_space(space, &installed.server_id);
    if !installed.enabled {
        state.server_manager.set_disconnected(&key).await;
        mark_unavailable(state, space, &installed.server_id).await;
        return;
    }

    let Some(definition) = installed.get_definition() else {
        state.server_manager.set_disconnected(&key).await;
        mark_unavailable(state, space, &installed.server_id).await;
        return;
    };
    let profile = match resolve_linked_profile(
        installed,
        Some(state.runtime.repositories.credential_profile.as_ref()),
    )
    .await
    {
        Ok(profile) => profile,
        Err(e) => {
            state.server_manager.set_error(&key, e.to_string()).await;
            mark_unavailable(state, space, &installed.server_id).await;
            return;
        }
    };
    if missing_required_inputs(&definition.transport, installed, profile.as_ref()) {
        // Don't launch it with unresolved `${input:...}` placeholders, and
        // don't let it error-loop on the next start either.
        state.server_manager.set_disconnected(&key).await;
        mark_unavailable(state, space, &installed.server_id).await;
        if let Err(e) = state
            .runtime
            .repositories
            .installed_server
            .set_enabled(&installed.id, false)
            .await
        {
            warn!(error = %e, server_id = %installed.server_id, "[control] failed to disable server after its credential profile lost a required key");
        }
        // The event at the top went out before this write: tell the UI
        // again, or it keeps showing the server as enabled.
        state.emit(DomainEvent::ServerDisabled {
            space_id: space,
            server_id: installed.server_id.clone(),
        });
        return;
    }
    // Resolving the profile awaited: a disable (or removal) that landed
    // meanwhile wins, or connecting would turn the server back on.
    match state
        .runtime
        .repositories
        .installed_server
        .get(&installed.id)
        .await
    {
        Ok(Some(row)) if row.enabled => {}
        _ => return,
    }
    if let Err(e) = enable_and_connect_server(state, space, installed).await {
        warn!(error = %e.message, server_id = %installed.server_id, "[control] reconnect after a credential profile change failed");
    }
}

/// Rename a credential profile without touching its values.
async fn credential_profiles_rename(
    state: &ControlState,
    p: CredentialProfilesRenameParams,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid_param(&p.id, "credential profile id")?;
    let renamed = state
        .runtime
        .repositories
        .credential_profile
        .rename(&id, &p.name, chrono::Utc::now())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"renamed": renamed}))
}

/// Remove a credential profile and revoke its secrets from the servers that
/// were linked to it.
async fn credential_profiles_delete(
    state: &Arc<ControlState>,
    p: CredentialProfilesDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid_param(&p.id, "credential profile id")?;
    let linked = servers_linked_to_profile(state, &id).await?;
    state
        .runtime
        .repositories
        .credential_profile
        .delete(&id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    // The delete unlinked the rows (ON DELETE SET NULL); reflect it.
    let unlinked = linked
        .into_iter()
        .map(|mut installed| {
            installed.credential_profile_id = None;
            installed
        })
        .collect();
    state.profile_changes.push(state, unlinked);
    Ok(json!({"deleted": true}))
}

/// Count the installed servers that link to a credential profile.
async fn credential_profiles_usage_count(
    state: &ControlState,
    p: CredentialProfilesUsageCountParams,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid_param(&p.id, "credential profile id")?;
    let count = state
        .runtime
        .repositories
        .credential_profile
        .count_usages(&id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"count": count}))
}

// =============================================================================
// Built-in server configuration
// =============================================================================

/// Read the built-in server configuration of a Space.
async fn builtin_config_get(
    state: &ControlState,
    p: BuiltinConfigGetParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = &state.runtime.repositories.space_builtin_config;
    let server_enabled_override = repo
        .server_enabled_override(&p.space_id, &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let disabled_tools = repo
        .disabled_tools(&p.space_id, &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({
        "server_enabled_override": server_enabled_override,
        "disabled_tools": disabled_tools,
    }))
}

/// Enable or disable a built-in server in a Space.
async fn builtin_config_set_server(
    state: &ControlState,
    p: BuiltinConfigSetServerParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    state
        .runtime
        .repositories
        .space_builtin_config
        .set_server_enabled(&p.space_id, &p.server_id, p.enabled)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state.emit(DomainEvent::BuiltinServerConfigChanged { space_id });
    Ok(json!({"space_id": p.space_id, "server_id": p.server_id, "enabled": p.enabled}))
}

/// Enable or disable one tool of a built-in server.
async fn builtin_config_set_tool(
    state: &ControlState,
    p: BuiltinConfigSetToolParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    state
        .runtime
        .repositories
        .space_builtin_config
        .set_tool_enabled(&p.space_id, &p.server_id, &p.tool_name, p.enabled)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state.emit(DomainEvent::BuiltinServerConfigChanged { space_id });
    Ok(json!({
        "space_id": p.space_id,
        "server_id": p.server_id,
        "tool_name": p.tool_name,
        "enabled": p.enabled,
    }))
}

// =============================================================================
// Server features
// =============================================================================

/// Store one discovered feature.
async fn server_features_upsert(
    state: &ControlState,
    p: ServerFeaturesUpsertParams,
) -> Result<serde_json::Value, ApiError> {
    state
        .runtime
        .repositories
        .server_feature_core
        .upsert(&p.feature)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"upserted": p.feature.id}))
}

/// Remove one stored feature.
async fn server_features_delete(
    state: &ControlState,
    p: ServerFeaturesDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid_param(&p.id, "feature id")?;
    state
        .runtime
        .repositories
        .server_feature_core
        .delete(&id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"deleted": p.id}))
}

/// Read one stored feature by id.
async fn servers_get_feature(
    state: &ControlState,
    p: ServersGetFeatureParams,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid_param(&p.id, "feature id")?;
    let feature = state
        .runtime
        .repositories
        .server_feature_core
        .get(&id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    match feature {
        Some(feature) => Ok(serde_json::to_value(feature).expect("ServerFeature is serializable")),
        None => Ok(serde_json::Value::Null),
    }
}

/// Report the runtime connection status of every server in a Space.
///
/// The daemon owns the server manager and the connection pool, so this is the
/// only place that knows whether a server is connected right now. The desktop
/// in attached mode renders exactly this map.
async fn servers_status(
    state: &ControlState,
    p: ServersStatusParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    let statuses = state.server_manager.get_all_statuses(space).await;
    let mut out = serde_json::Map::with_capacity(statuses.len());
    for (server_id, (status, flow_id, has_connected, message)) in statuses {
        out.insert(
            server_id.clone(),
            json!({
                "server_id": server_id,
                "status": status,
                "flow_id": flow_id,
                "has_connected_before": has_connected,
                "message": message,
            }),
        );
    }
    Ok(serde_json::Value::Object(out))
}

/// Close a server's connection without disabling it.
///
/// Mirrors the desktop's `disconnect_server_v2`: the server stays enabled and
/// will reconnect on the next gateway start, but its live connection and any
/// pending OAuth flow are dropped now, and its features stop being offered.
/// An OAuth server goes to `auth_required` (it can reconnect with its stored
/// tokens); any other server goes to `disconnected`.
async fn servers_disconnect(
    state: &ControlState,
    p: ServersDisconnectParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    state.pool_service.remove_instance(space, &p.server_id);
    state
        .pool_service
        .oauth_manager()
        .cancel_flow_for_space(space, &p.server_id);

    let is_oauth = state
        .runtime
        .repositories
        .installed_server
        .get_by_server_id(&space.to_string(), &p.server_id)
        .await
        .ok()
        .flatten()
        .and_then(|installed| installed.get_definition())
        .is_some_and(|def| matches!(def.auth, Some(mcpmux_core::AuthConfig::Oauth)));

    let key = ServerKey::new(space, p.server_id.clone());
    if is_oauth {
        state.server_manager.set_auth_required(&key, None).await;
    } else {
        state.server_manager.set_disconnected(&key).await;
    }
    mark_unavailable(state, space, &p.server_id).await;
    Ok(json!({"disconnected": true, "server_id": p.server_id}))
}

/// Cancel a pending OAuth flow and reset the server to `auth_required`.
async fn servers_cancel_auth(
    state: &ControlState,
    p: ServersDisconnectParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    state
        .pool_service
        .oauth_manager()
        .cancel_flow_for_space(space, &p.server_id);
    if let Some(installed) = state
        .runtime
        .repositories
        .installed_server
        .get_by_server_id(&space.to_string(), &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        let _ = state
            .runtime
            .repositories
            .installed_server
            .set_oauth_connected(&installed.id, false)
            .await;
    }
    let key = ServerKey::new(space, p.server_id.clone());
    state
        .server_manager
        .set_auth_required(&key, Some("Authentication cancelled".to_string()))
        .await;
    Ok(json!({"cancelled": true, "server_id": p.server_id}))
}

/// Log out a server: drop its connection, tokens and `oauth_connected` flag,
/// keeping it enabled so it can reconnect after a fresh login.
async fn servers_logout(
    state: &ControlState,
    p: ServersDisconnectParams,
) -> Result<serde_json::Value, ApiError> {
    let space = resolve_space(state, p.space_id.as_deref()).await?;
    state.pool_service.remove_instance(space, &p.server_id);
    state
        .pool_service
        .oauth_manager()
        .cancel_flow_for_space(space, &p.server_id);
    state
        .runtime
        .repositories
        .credential
        .delete_all(&space, &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Some(installed) = state
        .runtime
        .repositories
        .installed_server
        .get_by_server_id(&space.to_string(), &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        let _ = state
            .runtime
            .repositories
            .installed_server
            .set_oauth_connected(&installed.id, false)
            .await;
    }
    let key = ServerKey::new(space, p.server_id.clone());
    state
        .server_manager
        .set_auth_required(&key, Some("Logged out - please reconnect".to_string()))
        .await;
    mark_unavailable(state, space, &p.server_id).await;
    Ok(json!({"logged_out": true, "server_id": p.server_id}))
}

// =============================================================================
// FeatureSet rows and the desktop's client list
// =============================================================================

/// Create or replace one FeatureSet row as a whole, members and
/// `auto_include` included: the repository write of the desktop app attached
/// to the daemon, which keeps the id the desktop generated.
async fn feature_sets_save(
    state: &ControlState,
    p: FeatureSetsSaveParams,
) -> Result<serde_json::Value, ApiError> {
    let mut feature_set = p.feature_set;
    let space_raw = feature_set
        .space_id
        .as_deref()
        .ok_or_else(|| ApiError::invalid("a FeatureSet must belong to a Space"))?;
    let space = resolve_space(state, Some(space_raw)).await?;
    let repo = &state.runtime.repositories.feature_set;
    let existing = repo.get_with_members(&feature_set.id).await?;
    match &existing {
        Some(_) if p.auto_include_toggle => {
            // Turning auto-include on or off is more than a flag: off keeps
            // what the set granted as its members, on drops the members.
            repo.set_auto_include(&feature_set.id, feature_set.auto_include)
                .await
                .map_err(|e| ApiError::conflict(e.to_string()))?;
            let after = repo
                .get_with_members(&feature_set.id)
                .await?
                .ok_or_else(|| ApiError::not_found("FeatureSet not found"))?;
            feature_set.members = after.members;
            feature_set.auto_include = after.auto_include;
        }
        // Stored as sent: an explicit member list, even an empty one with
        // auto-include off, is a manual selection.
        Some(_) => repo
            .update(&feature_set)
            .await
            .map_err(|e| ApiError::conflict(e.to_string()))?,
        None => repo
            .create(&feature_set)
            .await
            .map_err(|e| ApiError::conflict(e.to_string()))?,
    }
    match existing {
        None => state.emit(DomainEvent::FeatureSetCreated {
            space_id: space,
            feature_set_id: feature_set.id.clone(),
            name: feature_set.name.clone(),
            feature_set_type: Some(feature_set.feature_set_type.as_str().to_string()),
        }),
        Some(before) => {
            state.emit(DomainEvent::FeatureSetUpdated {
                space_id: space,
                feature_set_id: feature_set.id.clone(),
                name: feature_set.name.clone(),
            });
            let added = feature_set
                .members
                .iter()
                .filter(|m| !before.members.iter().any(|b| b.member_id == m.member_id))
                .count();
            let removed = before
                .members
                .iter()
                .filter(|b| {
                    !feature_set
                        .members
                        .iter()
                        .any(|m| m.member_id == b.member_id)
                })
                .count();
            // A member switched between include and exclude changes what the
            // set grants as much as one added or removed.
            let remoded = feature_set.members.iter().any(|m| {
                before
                    .members
                    .iter()
                    .any(|b| b.member_id == m.member_id && b.mode != m.mode)
            });
            if added > 0
                || removed > 0
                || remoded
                || before.auto_include != feature_set.auto_include
            {
                state.emit(DomainEvent::FeatureSetMembersChanged {
                    space_id: space,
                    feature_set_id: feature_set.id.clone(),
                    added_count: added,
                    removed_count: removed,
                });
            }
        }
    }
    Ok(serde_json::to_value(&feature_set).expect("FeatureSet is serializable"))
}

/// List the desktop's client list (`mcpmux_core::Client` rows).
async fn legacy_clients_list(state: &ControlState) -> Result<serde_json::Value, ApiError> {
    let clients = state.runtime.repositories.client.list().await?;
    Ok(serde_json::to_value(clients).expect("Client is serializable"))
}

/// Create or replace one row of the desktop's client list.
async fn legacy_clients_save(
    state: &ControlState,
    p: LegacyClientsSaveParams,
) -> Result<serde_json::Value, ApiError> {
    let repo = &state.runtime.repositories.client;
    match repo.get(&p.client.id).await? {
        Some(_) => repo.update(&p.client).await?,
        None => repo.create(&p.client).await?,
    }
    Ok(json!({"id": p.client.id}))
}

/// Remove one row of the desktop's client list.
async fn legacy_clients_delete(
    state: &ControlState,
    p: LegacyClientsDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid_param(&p.id, "client id")?;
    state.runtime.repositories.client.delete(&id).await?;
    Ok(json!({"deleted": p.id}))
}

// =============================================================================
// Outbound OAuth registrations
// =============================================================================

/// Convert a registration into its wire form for a read.
///
/// The client secret stays in the daemon, which is the only process that talks
/// to the authorization server; reads carry `client_secret: null`.
fn outbound_oauth_to_wire(
    registration: &mcpmux_core::domain::OutboundOAuthRegistration,
) -> OutboundOauthWire {
    OutboundOauthWire {
        id: registration.id.to_string(),
        space_id: registration.space_id.to_string(),
        server_id: registration.server_id.clone(),
        server_url: registration.server_url.clone(),
        client_id: registration.client_id.clone(),
        client_secret: None,
        has_client_secret: registration.client_secret.is_some(),
        client_secret_expires_at: registration.client_secret_expires_at,
        token_endpoint_auth_method: registration.token_endpoint_auth_method.clone(),
        redirect_uri: registration.redirect_uri.clone(),
        metadata: registration
            .metadata
            .as_ref()
            .map(|m| serde_json::to_value(m).unwrap_or(serde_json::Value::Null)),
        created_at: Some(registration.created_at),
        updated_at: Some(registration.updated_at),
    }
}

/// List the outbound OAuth registrations of a Space.
async fn outbound_oauth_list(
    state: &ControlState,
    p: OutboundOauthListParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    let rows = state
        .runtime
        .repositories
        .backend_oauth
        .list_for_space(&space_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let registrations: Vec<OutboundOauthWire> = rows.iter().map(outbound_oauth_to_wire).collect();
    Ok(json!(registrations))
}

/// Read one outbound OAuth registration.
async fn outbound_oauth_get(
    state: &ControlState,
    p: OutboundOauthGetParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    let registration = state
        .runtime
        .repositories
        .backend_oauth
        .get(&space_id, &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({
        "registration": registration.as_ref().map(outbound_oauth_to_wire),
    }))
}

/// Write one outbound OAuth registration.
async fn outbound_oauth_save(
    state: &ControlState,
    p: OutboundOauthSaveParams,
) -> Result<serde_json::Value, ApiError> {
    use mcpmux_core::domain::OutboundOAuthRegistration;

    let id = parse_uuid_param(&p.registration.id, "registration id")?;
    let space_id = parse_uuid_param(&p.registration.space_id, "space id")?;
    let now = chrono::Utc::now();
    let metadata = match p.registration.metadata.clone() {
        Some(serde_json::Value::Null) | None => None,
        Some(value) => Some(
            serde_json::from_value(value)
                .map_err(|e| ApiError::invalid(format!("invalid OAuth metadata: {e}")))?,
        ),
    };
    // Reads redact the secret, so a registration read and saved back arrives
    // without one. Keep the stored secret for the same client instead of
    // erasing it.
    let client_secret = match p.registration.client_secret.clone() {
        Some(secret) => Some(secret),
        None => state
            .runtime
            .repositories
            .backend_oauth
            .get(&space_id, &p.registration.server_id)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .filter(|stored| stored.client_id == p.registration.client_id)
            .and_then(|stored| stored.client_secret),
    };
    let registration = OutboundOAuthRegistration {
        id,
        space_id,
        server_id: p.registration.server_id.clone(),
        server_url: p.registration.server_url.clone(),
        client_id: p.registration.client_id.clone(),
        client_secret,
        client_secret_expires_at: p.registration.client_secret_expires_at,
        token_endpoint_auth_method: p.registration.token_endpoint_auth_method.clone(),
        redirect_uri: p.registration.redirect_uri.clone(),
        metadata,
        created_at: p.registration.created_at.unwrap_or(now),
        updated_at: p.registration.updated_at.unwrap_or(now),
    };
    state
        .runtime
        .repositories
        .backend_oauth
        .save(&registration)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"saved": true}))
}

/// Remove one outbound OAuth registration.
async fn outbound_oauth_delete(
    state: &ControlState,
    p: OutboundOauthDeleteParams,
) -> Result<serde_json::Value, ApiError> {
    let space_id = parse_uuid_param(&p.space_id, "space id")?;
    state
        .runtime
        .repositories
        .backend_oauth
        .delete(&space_id, &p.server_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({"deleted": true}))
}

#[cfg(test)]
mod master_key_check_tests {
    use super::check_master_key_source;
    use mcpmux_control::CheckStatus;
    use mcpmux_runtime::master_key::KeySource;

    #[test]
    fn a_key_file_left_next_to_a_keychain_key_is_flagged() {
        let keys = tempfile::tempdir().unwrap();
        let check = check_master_key_source(Some(KeySource::Keychain), keys.path());
        assert_eq!(check.status, CheckStatus::Ok);

        std::fs::write(keys.path().join("master.key"), b"old").unwrap();
        let check = check_master_key_source(Some(KeySource::Keychain), keys.path());
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.message.contains("isn't in use"), "{}", check.message);

        // With the file key in use, that file is the key: not flagged.
        let check = check_master_key_source(Some(KeySource::File), keys.path());
        assert_eq!(check.status, CheckStatus::Ok);
        assert_eq!(
            check_master_key_source(None, keys.path()).status,
            CheckStatus::Skip
        );
    }
}

#[cfg(test)]
mod undo_import_tests {
    use super::undo_import;
    use mcpmux_core::application::UserSpaceSyncService;
    use mcpmux_core::InstalledServerRepository;
    use mcpmux_storage::{
        generate_master_key, Database, FieldEncryptor, SqliteInstalledServerRepository,
    };
    use std::sync::Arc;

    const SPACE: &str = "00000000-0000-0000-0000-000000000001";

    async fn setup() -> (tempfile::TempDir, Arc<SqliteInstalledServerRepository>) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(tokio::sync::Mutex::new(Database::open_in_memory().unwrap()));
        let key = generate_master_key().unwrap();
        let repo = Arc::new(SqliteInstalledServerRepository::new(
            db,
            Arc::new(FieldEncryptor::new(&key).unwrap()),
        ));
        (dir, repo)
    }

    async fn installed(repo: &SqliteInstalledServerRepository) -> Vec<String> {
        let mut ids: Vec<String> = repo
            .list_for_space(SPACE)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.server_id)
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn undoing_a_first_import_removes_its_servers_and_file() {
        let (dir, repo) = setup().await;
        let sync = UserSpaceSyncService::new(repo.clone());
        let file = dir.path().join(format!("{SPACE}.json"));
        std::fs::write(&file, r#"{"mcpServers":{"new":{"command":"echo"}}}"#).unwrap();
        sync.sync_from_file(SPACE, &file).await.unwrap();
        assert_eq!(installed(&repo).await, ["new"]);

        undo_import(&sync, SPACE, &file, None).await;
        assert!(!file.exists());
        assert!(installed(&repo).await.is_empty());
    }

    #[tokio::test]
    async fn undoing_an_import_restores_the_previous_file_and_servers() {
        let (dir, repo) = setup().await;
        let sync = UserSpaceSyncService::new(repo.clone());
        let file = dir.path().join(format!("{SPACE}.json"));
        let previous = r#"{"mcpServers":{"kept":{"command":"echo"}}}"#;
        std::fs::write(&file, previous).unwrap();
        sync.sync_from_file(SPACE, &file).await.unwrap();
        let backup = file.with_extension("json.mcpmux-bak");
        std::fs::copy(&file, &backup).unwrap();
        std::fs::write(&file, r#"{"mcpServers":{"new":{"command":"echo"}}}"#).unwrap();
        sync.sync_from_file(SPACE, &file).await.unwrap();
        assert_eq!(installed(&repo).await, ["new"]);

        undo_import(&sync, SPACE, &file, Some(&backup)).await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), previous);
        assert_eq!(installed(&repo).await, ["kept"]);
    }
}

#[cfg(all(test, unix))]
mod private_paths_tests {
    use super::check_private_paths;
    use mcpmux_control::CheckStatus;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_chmod_hint_quotes_paths_with_spaces() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("Application Support").join("mcpmux");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();

        let check = check_private_paths(&data, &data.join("logs"), &data.join("mcpmux.db"));
        assert_eq!(check.status, CheckStatus::Warn);
        let hint = check.hint.unwrap();
        assert_eq!(hint, format!("run: chmod 700 '{}'", data.display()));
    }

    #[test]
    fn a_directory_that_cannot_be_checked_is_not_reported_ok() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let missing_logs = root.path().join("elsewhere").join("logs");

        let check = check_private_paths(&data, &missing_logs, &data.join("mcpmux.db"));
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.message.contains("cannot check"), "{}", check.message);
    }
}

#[cfg(test)]
mod custom_server_validation_tests {
    use super::validate_custom_server_params;
    use mcpmux_control::ServersCreateParams;
    use std::collections::HashMap;

    #[test]
    fn validates_stdio_and_http_transports() {
        let stdio = ServersCreateParams {
            server_id: "My Custom_Server".into(),
            command: Some("npx".into()),
            args: vec!["-y".into(), "pkg".into()],
            ..Default::default()
        };
        assert_eq!(
            validate_custom_server_params(&stdio).unwrap(),
            "mycustomserver"
        );

        let http = ServersCreateParams {
            server_id: "remote-mcp".into(),
            url: Some("https://example.com/${input:TENANT}/mcp".into()),
            headers: HashMap::from([("Authorization".into(), "Bearer tok".into())]),
            ..Default::default()
        };
        assert_eq!(validate_custom_server_params(&http).unwrap(), "remote-mcp");

        let both = ServersCreateParams {
            server_id: "bad".into(),
            command: Some("echo".into()),
            url: Some("https://example.com/mcp".into()),
            ..Default::default()
        };
        assert!(validate_custom_server_params(&both).is_err());

        let stdio_with_headers = ServersCreateParams {
            server_id: "bad-headers".into(),
            command: Some("echo".into()),
            headers: HashMap::from([("X-Test".into(), "1".into())]),
            ..Default::default()
        };
        assert!(validate_custom_server_params(&stdio_with_headers).is_err());

        let bad_scheme = ServersCreateParams {
            server_id: "bad-url".into(),
            url: Some("ftp://example.com/mcp".into()),
            ..Default::default()
        };
        assert!(validate_custom_server_params(&bad_scheme).is_err());

        for bad_id in [
            "..",
            ".",
            "../escape",
            "con",
            "NUL",
            "com1",
            "lpt9",
            "-lead",
            "trail-",
        ] {
            let p = ServersCreateParams {
                server_id: bad_id.into(),
                command: Some("echo".into()),
                ..Default::default()
            };
            assert!(
                validate_custom_server_params(&p).is_err(),
                "expected server_id '{bad_id}' to be rejected"
            );
        }

        let upper_scheme = ServersCreateParams {
            server_id: "upper-url".into(),
            url: Some("HTTPS://example.com/mcp".into()),
            ..Default::default()
        };
        assert_eq!(
            validate_custom_server_params(&upper_scheme).unwrap(),
            "upper-url"
        );
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    #[test]
    fn the_tag_key_is_kept_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("redaction.key");
        let first = load_or_create_tag_key(&path).unwrap();
        assert_eq!(load_or_create_tag_key(&path).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Anything that is not a key is replaced.
        std::fs::write(&path, b"short").unwrap();
        let replaced = load_or_create_tag_key(&path).unwrap();
        assert_ne!(replaced, first);
        assert_eq!(load_or_create_tag_key(&path).unwrap(), replaced);
    }

    #[test]
    fn args_tags_tell_lists_apart() {
        let tag = |v: &[&str]| args_tag(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(tag(&["a", "b"]), tag(&["a", "b"]));
        assert_ne!(tag(&["ab", "c"]), tag(&["a", "bc"]));
        assert_eq!(tag(&["x"]).len(), 16);
    }

    fn server_with_inputs() -> mcpmux_core::InstalledServer {
        let definition: mcpmux_core::ServerDefinition = serde_json::from_value(json!({
            "id": "redact",
            "name": "Redact",
            "transport": {
                "type": "stdio",
                "command": "echo",
                "metadata": {"inputs": [
                    {"id": "api_url", "label": "URL", "secret": false},
                    {"id": "api_key", "label": "Key", "secret": true}
                ]}
            }
        }))
        .unwrap();
        let mut server =
            mcpmux_core::InstalledServer::new("00000000-0000-0000-0000-000000000001", "redact")
                .with_definition(&definition);
        server.input_values = HashMap::from([
            ("api_url".to_string(), "https://example.com".to_string()),
            ("api_key".to_string(), "sk-live".to_string()),
            ("undeclared".to_string(), "literal-secret".to_string()),
            ("empty_key".to_string(), String::new()),
        ]);
        server
    }

    #[test]
    fn reads_hide_secret_and_undeclared_inputs_only() {
        let redacted = redact_server_secrets(server_with_inputs());
        assert_eq!(redacted.input_values["api_url"], "https://example.com");
        assert_eq!(redacted.input_values["api_key"], REDACTED_SECRET);
        assert_eq!(redacted.input_values["undeclared"], REDACTED_SECRET);
        // Nothing to hide: an empty value stays empty, so "not set" shows.
        assert_eq!(redacted.input_values["empty_key"], "");
    }

    #[test]
    fn a_redacted_row_sent_back_keeps_the_stored_values() {
        let stored = server_with_inputs();
        let mut incoming = redact_server_secrets(stored.clone()).input_values;
        incoming.insert("api_url".to_string(), "https://changed.example".to_string());
        restore_redacted(&mut incoming, Some(&stored.input_values), "input").unwrap();
        assert_eq!(incoming["api_key"], "sk-live");
        assert_eq!(incoming["undeclared"], "literal-secret");
        assert_eq!(incoming["api_url"], "https://changed.example");
    }

    #[test]
    fn a_placeholder_without_a_stored_value_is_refused() {
        let mut incoming = HashMap::from([("api_key".to_string(), REDACTED_SECRET.to_string())]);
        assert!(restore_redacted(&mut incoming, None, "input").is_err());
        let stored = HashMap::from([("other".to_string(), "x".to_string())]);
        assert!(restore_redacted(&mut incoming, Some(&stored), "input").is_err());
    }

    #[test]
    fn a_value_typed_onto_the_placeholder_is_refused() {
        let stored = HashMap::from([("api_key".to_string(), "sk-live".to_string())]);
        let mut incoming = HashMap::from([("api_key".to_string(), format!("{REDACTED_SECRET}x"))]);
        assert!(restore_redacted(&mut incoming, Some(&stored), "input").is_err());
    }

    #[test]
    fn overrides_are_hidden_and_come_back_by_key_and_position() {
        let mut stored = server_with_inputs();
        stored.env_overrides =
            HashMap::from([("OPENAI_API_KEY".to_string(), "sk-env".to_string())]);
        stored.extra_headers =
            HashMap::from([("Authorization".to_string(), "Bearer tok".to_string())]);
        stored.args_append = vec!["--token".to_string(), "t0k3n".to_string()];
        let redacted = redact_server_secrets(stored.clone());
        let shown = serde_json::to_string(&redacted).unwrap();
        for secret in ["sk-env", "Bearer tok", "t0k3n", "sk-live"] {
            assert!(!shown.contains(secret), "{secret} leaked");
        }
        assert_eq!(redacted.env_overrides["OPENAI_API_KEY"], REDACTED_SECRET);
        assert!(redacted.args_append[1].starts_with(&format!("{REDACTED_SECRET}#1@")));

        // The caller moved the arguments and added one: each placeholder
        // still finds its own stored value.
        let mut args = vec![
            "--verbose".to_string(),
            redacted.args_append[1].clone(),
            redacted.args_append[0].clone(),
        ];
        restore_redacted_args(&mut args, &stored.args_append).unwrap();
        assert_eq!(args, ["--verbose", "t0k3n", "--token"]);

        let mut unknown = vec![format!(
            "{REDACTED_SECRET}#7@{}",
            args_tag(&stored.args_append)
        )];
        assert!(restore_redacted_args(&mut unknown, &stored.args_append).is_err());
        let mut untagged = vec![format!("{REDACTED_SECRET}#1")];
        assert!(restore_redacted_args(&mut untagged, &stored.args_append).is_err());
        // The stored list changed since the read: an index into the old
        // list could pick another argument, so the write is refused.
        let mut changed = stored.args_append.clone();
        changed.insert(0, "--verbose".to_string());
        let mut stale = vec![redacted.args_append[1].clone()];
        assert!(restore_redacted_args(&mut stale, &changed).is_err());
        let mut bare = vec![REDACTED_SECRET.to_string()];
        assert!(restore_redacted_args(&mut bare, &stored.args_append).is_err());
        let mut typed = vec![format!("x{REDACTED_SECRET}#0")];
        assert!(restore_redacted_args(&mut typed, &stored.args_append).is_err());
        assert!(refuse_placeholders([&redacted.args_append[0]], "definition").is_err());
        assert!(refuse_placeholders([&"plain".to_string()], "definition").is_ok());
    }

    #[test]
    fn configure_changes_restore_and_keep_removals() {
        let stored = HashMap::from([("api_key".to_string(), "sk-live".to_string())]);
        let mut changes = HashMap::from([
            ("api_key".to_string(), Some(REDACTED_SECRET.to_string())),
            ("gone".to_string(), None),
        ]);
        restore_redacted_changes(&mut changes, &stored, "input").unwrap();
        assert_eq!(changes["api_key"].as_deref(), Some("sk-live"));
        assert_eq!(changes["gone"], None);
    }
}
