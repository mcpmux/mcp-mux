//! Versioned local control protocol for the McpMux daemon (`mcpmuxd`) and the
//! operator CLI (`mcpmux`).
//!
//! The CLI never writes the SQLite database directly. Every operation is a
//! newline-delimited JSON request/response over a local control endpoint owned
//! by the daemon (Unix domain socket on Unix, Named Pipe on Windows). This
//! crate holds only the wire types and framing helpers so the daemon and the
//! CLI cannot drift apart.
//!
//! Wire format: one JSON object per line, terminated by `\n`.
//!
//! ```json
//! {"version":1,"request_id":"...","method":"spaces.list","params":{}}
//! {"version":1,"request_id":"...","ok":true,"data":[...]}
//! {"version":1,"request_id":"...","ok":false,"error":{"code":"...","message":"..."}}
//! ```
//!
//! `events.subscribe` upgrades the connection to a one-way stream of
//! [`EventEnvelope`] lines (no `request_id` correlation after the ack).

#[cfg(windows)]
pub mod windows_pipe;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;

/// Protocol version. Bump on any breaking wire change.
pub const PROTOCOL_VERSION: u32 = 1;

/// Hard cap on a single frame (request or response) to bound memory use.
pub const MAX_FRAME_LEN: usize = 8 * 1024 * 1024;

/// Stable machine-readable error codes returned in [`ErrorBody::code`].
pub mod codes {
    /// The request's declared protocol version is not supported.
    pub const INCOMPATIBLE_VERSION: &str = "incompatible_version";
    /// The `method` was unknown or not implemented.
    pub const UNKNOWN_METHOD: &str = "unknown_method";
    /// The `params` payload failed to deserialize or validate.
    pub const INVALID_PARAMS: &str = "invalid_params";
    /// A referenced entity (space, server, feature set, ...) does not exist.
    pub const NOT_FOUND: &str = "not_found";
    /// The operation conflicts with existing state (duplicate, in use, ...).
    pub const CONFLICT: &str = "conflict";
    /// The daemon failed to complete an otherwise valid request.
    pub const INTERNAL: &str = "internal";
    /// The frame was malformed or exceeded [`crate::MAX_FRAME_LEN`].
    pub const BAD_FRAME: &str = "bad_frame";
}

/// A single request line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestEnvelope {
    /// Protocol version the client speaks.
    pub version: u32,
    /// Client-chosen correlation id, echoed back verbatim.
    pub request_id: String,
    /// Dotted method name, e.g. `spaces.list`. See [`Method`].
    pub method: String,
    /// Method-specific parameters. Absent params are equivalent to `{}`.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// A successful or failed response line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    /// Protocol version the daemon speaks (always the daemon's, not the
    /// client's — a version-mismatch error must still carry a parseable body).
    pub version: u32,
    /// Echo of [`RequestEnvelope::request_id`].
    pub request_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl ResponseEnvelope {
    /// Build a success response carrying `data`.
    pub fn ok<T: Serialize>(request_id: impl Into<String>, data: &T) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            ok: true,
            data: serde_json::to_value(data).ok(),
            error: None,
        }
    }

    /// Build an error response carrying a stable [`codes`] value.
    pub fn error(
        request_id: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            ok: false,
            data: None,
            error: Some(ErrorBody {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

/// Machine-readable error payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

/// A server-pushed event line on an `events.subscribe` connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub version: u32,
    pub event: mcpmux_core::DomainEvent,
}

impl EventEnvelope {
    pub fn new(event: mcpmux_core::DomainEvent) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            event,
        }
    }
}

/// Recognised control methods. Unknown strings are rejected by the daemon with
/// [`codes::UNKNOWN_METHOD`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Ping,
    Status,
    Health,
    Doctor,
    SpacesList,
    SpacesGet,
    SpacesCreate,
    SpacesDelete,
    SpacesSetDefault,
    SpacesUpdate,
    BaseDirsList,
    BaseDirsAdd,
    BaseDirsRemove,
    FeatureSetsList,
    FeatureSetsGet,
    FeatureSetsCreate,
    FeatureSetsUpdate,
    FeatureSetsDelete,
    FeatureSetsAddMember,
    FeatureSetsRemoveMember,
    ServersList,
    ServersListFull,
    ServersGet,
    ServersInspect,
    ServersFeatures,
    RegistryList,
    RegistrySearch,
    LibraryList,
    LibrarySave,
    LibraryDelete,
    ServersAdd,
    ServersCreate,
    ServersConfigure,
    ServersEnable,
    ServersDisable,
    ServersRemove,
    ServersSave,
    ServersAuthenticate,
    WorkspacesList,
    WorkspacesBind,
    WorkspacesUnbind,
    ClientsList,
    ClientsCreate,
    ClientsDelete,
    LogsList,
    LogsClear,
    ConfigExport,
    ConfigExportSpace,
    ConfigImport,
    ConfigValidate,
    WorkspaceConfig,
    EventsSubscribe,
    PortGet,
    PortSet,
    PortClear,
    SettingsGet,
    SettingsSet,
    SettingsDelete,
    SettingsList,
    CredentialsList,
    CredentialsGet,
    CredentialsSave,
    CredentialsDelete,
    CredentialsDeleteAll,
    CredentialsClearTokens,
    CredentialProfilesList,
    CredentialProfilesGet,
    CredentialProfilesSave,
    CredentialProfilesRename,
    CredentialProfilesDelete,
    CredentialProfilesUsageCount,
    BuiltinConfigGet,
    BuiltinConfigSetServer,
    BuiltinConfigSetTool,
    ServerFeaturesUpsert,
    ServerFeaturesDelete,
    ServersGetFeature,
    ServersStatus,
    ServersDisconnect,
    ServersCancelAuth,
    ServersLogout,
    OutboundOauthList,
    OutboundOauthGet,
    OutboundOauthSave,
    OutboundOauthDelete,
    FeatureSetsSave,
    LegacyClientsList,
    LegacyClientsSave,
    LegacyClientsDelete,
}

/// Every method the protocol knows about.
///
/// Keeping the list next to the enum lets the tests assert that each method
/// round-trips through its wire name and that no two methods share one.
pub const ALL_METHODS: &[Method] = &[
    Method::Ping,
    Method::Status,
    Method::Health,
    Method::Doctor,
    Method::SpacesList,
    Method::SpacesGet,
    Method::SpacesCreate,
    Method::SpacesDelete,
    Method::SpacesSetDefault,
    Method::SpacesUpdate,
    Method::BaseDirsList,
    Method::BaseDirsAdd,
    Method::BaseDirsRemove,
    Method::FeatureSetsList,
    Method::FeatureSetsGet,
    Method::FeatureSetsCreate,
    Method::FeatureSetsUpdate,
    Method::FeatureSetsDelete,
    Method::FeatureSetsAddMember,
    Method::FeatureSetsRemoveMember,
    Method::ServersList,
    Method::ServersListFull,
    Method::ServersGet,
    Method::ServersInspect,
    Method::ServersFeatures,
    Method::RegistryList,
    Method::RegistrySearch,
    Method::LibraryList,
    Method::LibrarySave,
    Method::LibraryDelete,
    Method::ServersAdd,
    Method::ServersCreate,
    Method::ServersConfigure,
    Method::ServersEnable,
    Method::ServersDisable,
    Method::ServersRemove,
    Method::ServersSave,
    Method::ServersAuthenticate,
    Method::WorkspacesList,
    Method::WorkspacesBind,
    Method::WorkspacesUnbind,
    Method::ClientsList,
    Method::ClientsCreate,
    Method::ClientsDelete,
    Method::LogsList,
    Method::LogsClear,
    Method::ConfigExport,
    Method::ConfigExportSpace,
    Method::ConfigImport,
    Method::ConfigValidate,
    Method::WorkspaceConfig,
    Method::EventsSubscribe,
    Method::PortGet,
    Method::PortSet,
    Method::PortClear,
    Method::SettingsGet,
    Method::SettingsSet,
    Method::SettingsDelete,
    Method::SettingsList,
    Method::CredentialsList,
    Method::CredentialsGet,
    Method::CredentialsSave,
    Method::CredentialsDelete,
    Method::CredentialsDeleteAll,
    Method::CredentialsClearTokens,
    Method::CredentialProfilesList,
    Method::CredentialProfilesGet,
    Method::CredentialProfilesSave,
    Method::CredentialProfilesRename,
    Method::CredentialProfilesDelete,
    Method::CredentialProfilesUsageCount,
    Method::BuiltinConfigGet,
    Method::BuiltinConfigSetServer,
    Method::BuiltinConfigSetTool,
    Method::ServerFeaturesUpsert,
    Method::ServerFeaturesDelete,
    Method::ServersGetFeature,
    Method::ServersStatus,
    Method::ServersDisconnect,
    Method::ServersCancelAuth,
    Method::ServersLogout,
    Method::OutboundOauthList,
    Method::OutboundOauthGet,
    Method::OutboundOauthSave,
    Method::OutboundOauthDelete,
    Method::FeatureSetsSave,
    Method::LegacyClientsList,
    Method::LegacyClientsSave,
    Method::LegacyClientsDelete,
];

impl Method {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::Status => "status",
            Self::Health => "health",
            Self::Doctor => "doctor",
            Self::SpacesList => "spaces.list",
            Self::SpacesGet => "spaces.get",
            Self::SpacesCreate => "spaces.create",
            Self::SpacesDelete => "spaces.delete",
            Self::SpacesSetDefault => "spaces.set-default",
            Self::SpacesUpdate => "spaces.update",
            Self::BaseDirsList => "base-dirs.list",
            Self::BaseDirsAdd => "base-dirs.add",
            Self::BaseDirsRemove => "base-dirs.remove",
            Self::FeatureSetsList => "feature-sets.list",
            Self::FeatureSetsGet => "feature-sets.get",
            Self::FeatureSetsCreate => "feature-sets.create",
            Self::FeatureSetsUpdate => "feature-sets.update",
            Self::FeatureSetsDelete => "feature-sets.delete",
            Self::FeatureSetsAddMember => "feature-sets.add-member",
            Self::FeatureSetsRemoveMember => "feature-sets.remove-member",
            Self::ServersList => "servers.list",
            Self::ServersListFull => "servers.list-full",
            Self::ServersGet => "servers.get",
            Self::ServersInspect => "servers.inspect",
            Self::ServersFeatures => "servers.features",
            Self::RegistryList => "registry.list",
            Self::RegistrySearch => "registry.search",
            Self::LibraryList => "library.list",
            Self::LibrarySave => "library.save",
            Self::LibraryDelete => "library.delete",
            Self::ServersAdd => "servers.add",
            Self::ServersCreate => "servers.create",
            Self::ServersConfigure => "servers.configure",
            Self::ServersEnable => "servers.enable",
            Self::ServersDisable => "servers.disable",
            Self::ServersRemove => "servers.remove",
            Self::ServersSave => "servers.save",
            Self::ServersAuthenticate => "servers.authenticate",
            Self::WorkspacesList => "workspaces.list",
            Self::WorkspacesBind => "workspaces.bind",
            Self::WorkspacesUnbind => "workspaces.unbind",
            Self::ClientsList => "clients.list",
            Self::ClientsCreate => "clients.create",
            Self::ClientsDelete => "clients.delete",
            Self::LogsList => "logs.list",
            Self::LogsClear => "logs.clear",
            Self::ConfigExport => "config.export",
            Self::ConfigExportSpace => "config.export-space",
            Self::ConfigImport => "config.import",
            Self::ConfigValidate => "config.validate",
            Self::WorkspaceConfig => "workspace.config",
            Self::EventsSubscribe => "events.subscribe",
            Self::PortGet => "port.get",
            Self::PortSet => "port.set",
            Self::PortClear => "port.clear",
            Self::SettingsGet => "settings.get",
            Self::SettingsSet => "settings.set",
            Self::SettingsDelete => "settings.delete",
            Self::SettingsList => "settings.list",
            Self::CredentialsList => "credentials.list",
            Self::CredentialsGet => "credentials.get",
            Self::CredentialsSave => "credentials.save",
            Self::CredentialsDelete => "credentials.delete",
            Self::CredentialsDeleteAll => "credentials.delete-all",
            Self::CredentialsClearTokens => "credentials.clear-tokens",
            Self::CredentialProfilesList => "credential-profiles.list",
            Self::CredentialProfilesGet => "credential-profiles.get",
            Self::CredentialProfilesSave => "credential-profiles.save",
            Self::CredentialProfilesRename => "credential-profiles.rename",
            Self::CredentialProfilesDelete => "credential-profiles.delete",
            Self::CredentialProfilesUsageCount => "credential-profiles.usage-count",
            Self::BuiltinConfigGet => "builtin-config.get",
            Self::BuiltinConfigSetServer => "builtin-config.set-server",
            Self::BuiltinConfigSetTool => "builtin-config.set-tool",
            Self::ServerFeaturesUpsert => "server-features.upsert",
            Self::ServerFeaturesDelete => "server-features.delete",
            Self::ServersGetFeature => "servers.get-feature",
            Self::ServersStatus => "servers.status",
            Self::ServersDisconnect => "servers.disconnect",
            Self::ServersCancelAuth => "servers.cancel-auth",
            Self::ServersLogout => "servers.logout",
            Self::OutboundOauthList => "outbound-oauth.list",
            Self::OutboundOauthGet => "outbound-oauth.get",
            Self::OutboundOauthSave => "outbound-oauth.save",
            Self::OutboundOauthDelete => "outbound-oauth.delete",
            Self::FeatureSetsSave => "feature-sets.save",
            Self::LegacyClientsList => "legacy-clients.list",
            Self::LegacyClientsSave => "legacy-clients.save",
            Self::LegacyClientsDelete => "legacy-clients.delete",
        }
    }

    /// Parse a wire method name. Returns `None` for anything unrecognised.
    pub fn parse(value: &str) -> Option<Self> {
        let method = match value {
            "ping" => Self::Ping,
            "status" => Self::Status,
            "health" => Self::Health,
            "doctor" => Self::Doctor,
            "spaces.list" => Self::SpacesList,
            "spaces.get" => Self::SpacesGet,
            "spaces.create" => Self::SpacesCreate,
            "spaces.delete" => Self::SpacesDelete,
            "spaces.set-default" => Self::SpacesSetDefault,
            "spaces.update" => Self::SpacesUpdate,
            "base-dirs.list" => Self::BaseDirsList,
            "base-dirs.add" => Self::BaseDirsAdd,
            "base-dirs.remove" => Self::BaseDirsRemove,
            "feature-sets.list" => Self::FeatureSetsList,
            "feature-sets.get" => Self::FeatureSetsGet,
            "feature-sets.create" => Self::FeatureSetsCreate,
            "feature-sets.update" => Self::FeatureSetsUpdate,
            "feature-sets.delete" => Self::FeatureSetsDelete,
            "feature-sets.add-member" => Self::FeatureSetsAddMember,
            "feature-sets.remove-member" => Self::FeatureSetsRemoveMember,
            "servers.list" => Self::ServersList,
            "servers.list-full" => Self::ServersListFull,
            "servers.get" => Self::ServersGet,
            "servers.inspect" => Self::ServersInspect,
            "servers.features" => Self::ServersFeatures,
            "registry.list" => Self::RegistryList,
            "registry.search" => Self::RegistrySearch,
            "library.list" => Self::LibraryList,
            "library.save" => Self::LibrarySave,
            "library.delete" => Self::LibraryDelete,
            "servers.add" => Self::ServersAdd,
            "servers.create" => Self::ServersCreate,
            "servers.configure" => Self::ServersConfigure,
            "servers.enable" => Self::ServersEnable,
            "servers.disable" => Self::ServersDisable,
            "servers.remove" => Self::ServersRemove,
            "servers.save" => Self::ServersSave,
            "servers.authenticate" => Self::ServersAuthenticate,
            "workspaces.list" => Self::WorkspacesList,
            "workspaces.bind" => Self::WorkspacesBind,
            "workspaces.unbind" => Self::WorkspacesUnbind,
            "clients.list" => Self::ClientsList,
            "clients.create" => Self::ClientsCreate,
            "clients.delete" => Self::ClientsDelete,
            "logs.list" => Self::LogsList,
            "logs.clear" => Self::LogsClear,
            "config.export" => Self::ConfigExport,
            "config.export-space" => Self::ConfigExportSpace,
            "config.import" => Self::ConfigImport,
            "config.validate" => Self::ConfigValidate,
            "workspace.config" => Self::WorkspaceConfig,
            "events.subscribe" => Self::EventsSubscribe,
            "port.get" => Self::PortGet,
            "port.set" => Self::PortSet,
            "port.clear" => Self::PortClear,
            "settings.get" => Self::SettingsGet,
            "settings.set" => Self::SettingsSet,
            "settings.delete" => Self::SettingsDelete,
            "settings.list" => Self::SettingsList,
            "credentials.list" => Self::CredentialsList,
            "credentials.get" => Self::CredentialsGet,
            "credentials.save" => Self::CredentialsSave,
            "credentials.delete" => Self::CredentialsDelete,
            "credentials.delete-all" => Self::CredentialsDeleteAll,
            "credentials.clear-tokens" => Self::CredentialsClearTokens,
            "credential-profiles.list" => Self::CredentialProfilesList,
            "credential-profiles.get" => Self::CredentialProfilesGet,
            "credential-profiles.save" => Self::CredentialProfilesSave,
            "credential-profiles.rename" => Self::CredentialProfilesRename,
            "credential-profiles.delete" => Self::CredentialProfilesDelete,
            "credential-profiles.usage-count" => Self::CredentialProfilesUsageCount,
            "builtin-config.get" => Self::BuiltinConfigGet,
            "builtin-config.set-server" => Self::BuiltinConfigSetServer,
            "builtin-config.set-tool" => Self::BuiltinConfigSetTool,
            "server-features.upsert" => Self::ServerFeaturesUpsert,
            "server-features.delete" => Self::ServerFeaturesDelete,
            "servers.get-feature" => Self::ServersGetFeature,
            "servers.status" => Self::ServersStatus,
            "servers.disconnect" => Self::ServersDisconnect,
            "servers.cancel-auth" => Self::ServersCancelAuth,
            "servers.logout" => Self::ServersLogout,
            "outbound-oauth.list" => Self::OutboundOauthList,
            "outbound-oauth.get" => Self::OutboundOauthGet,
            "outbound-oauth.save" => Self::OutboundOauthSave,
            "outbound-oauth.delete" => Self::OutboundOauthDelete,
            "feature-sets.save" => Self::FeatureSetsSave,
            "legacy-clients.list" => Self::LegacyClientsList,
            "legacy-clients.save" => Self::LegacyClientsSave,
            "legacy-clients.delete" => Self::LegacyClientsDelete,
            _ => return None,
        };
        Some(method)
    }
}

// =============================================================================
// Method parameters
// =============================================================================

/// `status` takes no parameters.
pub type StatusParams = Empty;

/// `health` takes no parameters.
pub type HealthParams = Empty;

/// `doctor` takes no parameters.
pub type DoctorParams = Empty;

/// An empty params object. Accepts `null`, `{}`, or absent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Empty {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpacesGetParams {
    pub space_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpacesCreateParams {
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    /// Id for the new Space. The desktop app attached to the daemon builds
    /// the Space locally and hands back its id, so the daemon must store
    /// that id instead of minting its own. Omitted: the daemon picks one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpacesDeleteParams {
    pub space_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpacesUpdateParams {
    pub space_id: String,
    /// New display name. `None` leaves the name unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New icon. `None` (field absent) leaves the icon unchanged;
    /// `Some(None)` (field present and `null`) clears it.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<Option<String>>,
    /// New description. `None` (field absent) leaves the description
    /// unchanged; `Some(None)` (field present and `null`) clears it.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpacesSetDefaultParams {
    pub space_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaseDirsListParams {
    pub space_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaseDirsAddParams {
    pub space_id: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaseDirsRemoveParams {
    pub id: String,
}

/// `feature-sets.list` filters by space when `space_id` is set.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeatureSetsListParams {
    #[serde(default)]
    pub space_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSetsGetParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSetsCreateParams {
    pub space_id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSetsUpdateParams {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSetsDeleteParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSetsAddMemberParams {
    /// Feature set to add the member to.
    pub feature_set_id: String,
    /// Server whose discovered features should be added.
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
    /// Restrict to one feature type (`tool`, `prompt`, `resource`); all when
    /// omitted.
    #[serde(default)]
    pub feature_type: Option<String>,
    /// Optional feature-name filter; when set, only matching features are added.
    #[serde(default)]
    pub name: Option<String>,
    /// `include` (default) or `exclude`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Add exactly this feature, by its row id. When set, `server_id`,
    /// `feature_type` and `name` are ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_id: Option<String>,
}

/// `feature-sets.save` creates or replaces one FeatureSet row as a whole,
/// members and `auto_include` included. It is the repository write the
/// desktop app needs when attached to the daemon; `feature-sets.create` and
/// `feature-sets.update` stay the operator-facing partial edits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSetsSaveParams {
    pub feature_set: mcpmux_core::domain::FeatureSet,
    /// The write only turns auto-include on or off. The repository's toggle
    /// then applies: off keeps what the set granted as members, on drops
    /// them. Without it the row is stored as sent, so an empty member list
    /// with auto-include off grants nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_include_toggle: bool,
}

/// `legacy-clients.save` creates or replaces one row of the desktop's client
/// list (`mcpmux_core::Client`, the table behind `InboundMcpClientRepository`).
/// These are not the OAuth / API-key clients that `clients.*` manage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyClientsSaveParams {
    pub client: mcpmux_core::domain::Client,
}

/// `legacy-clients.delete` removes one row of the desktop's client list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyClientsDeleteParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSetsRemoveMemberParams {
    pub feature_set_id: String,
    /// Feature row id or feature name to remove.
    pub feature_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
    /// When true, `feature_id` is matched against `feature_name` rather than
    /// the feature row id. The server id must also be given in that case.
    #[serde(default)]
    pub by_name: bool,
    #[serde(default)]
    pub server_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServersListParams {
    #[serde(default)]
    pub space_id: Option<String>,
}

/// `settings.get` reads one application setting by key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsGetParams {
    pub key: String,
}

/// `settings.set` writes one application setting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsSetParams {
    pub key: String,
    pub value: String,
}

/// `settings.delete` removes one application setting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsDeleteParams {
    pub key: String,
}

/// `settings.list` lists the application settings, optionally filtered by a
/// key prefix.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsListParams {
    #[serde(default)]
    pub prefix: Option<String>,
}

/// `credentials.list` lists the credentials of a Space, or of one
/// (Space, server) pair when `server_id` is given.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CredentialsListParams {
    pub space_id: String,
    #[serde(default)]
    pub server_id: Option<String>,
}

/// `credentials.get` reads one credential by (Space, server, type).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialsGetParams {
    pub space_id: String,
    pub server_id: String,
    pub credential_type: String,
}

/// `credentials.save` writes one credential.
///
/// [`mcpmux_core::domain::Credential`] deliberately has no serde derives: it
/// holds a secret and the core crate keeps it out of any accidental
/// serialization. The wire type below mirrors it field for field so the
/// control protocol can carry it explicitly.
#[derive(Clone, Serialize, Deserialize)]
pub struct CredentialWire {
    pub space_id: String,
    pub server_id: String,
    pub credential_type: String,
    pub value: String,
    #[serde(default)]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub last_used: Option<chrono::DateTime<chrono::Utc>>,
}

impl std::fmt::Debug for CredentialWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        redacted_debug(f, "CredentialWire", self, &["value"])
    }
}

/// `Debug` for a wire type carrying secrets: its JSON form with the named
/// fields masked when set, so a logged request never shows a token.
fn redacted_debug<T: Serialize>(
    f: &mut std::fmt::Formatter<'_>,
    name: &str,
    value: &T,
    secrets: &[&str],
) -> std::fmt::Result {
    let mut json = serde_json::to_value(value).map_err(|_| std::fmt::Error)?;
    if let Some(map) = json.as_object_mut() {
        for key in secrets {
            if let Some(field) = map.get_mut(*key) {
                if !field.is_null() && field.as_str() != Some("") {
                    *field = serde_json::Value::String(REDACTED_SECRET.to_string());
                }
            }
        }
    }
    write!(f, "{name} {json}")
}

/// `credentials.list` and `credentials.get` answer with the wire type too.
/// Reads never carry the token: `value` is empty. OAuth tokens stay in the
/// daemon, which runs every flow and every connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialWireList {
    pub credentials: Vec<CredentialWire>,
}

/// `credentials.save` writes one credential.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialsSaveParams {
    pub credential: CredentialWire,
}

/// `credentials.delete` removes one credential by type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialsDeleteParams {
    pub space_id: String,
    pub server_id: String,
    pub credential_type: String,
}

/// `credentials.delete-all` removes every credential of a (Space, server) pair.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialsDeleteAllParams {
    pub space_id: String,
    pub server_id: String,
}

/// `credentials.clear-tokens` drops the OAuth tokens but keeps the client
/// registration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialsClearTokensParams {
    pub space_id: String,
    pub server_id: String,
}

/// `credential-profiles.list` lists the credential profiles, optionally
/// filtered by server id.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CredentialProfilesListParams {
    #[serde(default)]
    pub server_id: Option<String>,
}

/// `credential-profiles.get` reads one credential profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialProfilesGetParams {
    pub id: String,
}

/// `credential-profiles.save` writes one credential profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialProfilesSaveParams {
    pub profile: mcpmux_core::domain::CredentialProfile,
}

/// `credential-profiles.rename` renames a profile without touching its values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialProfilesRenameParams {
    pub id: String,
    pub name: String,
}

/// `credential-profiles.delete` removes a credential profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialProfilesDeleteParams {
    pub id: String,
}

/// `credential-profiles.usage-count` counts the installed servers that link to
/// a profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialProfilesUsageCountParams {
    pub id: String,
}

/// `builtin-config.get` reads the built-in server configuration of a Space:
/// the enable override of the server and the list of disabled tools.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltinConfigGetParams {
    pub space_id: String,
    pub server_id: String,
}

/// `builtin-config.set-server` enables or disables a built-in server in a Space.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltinConfigSetServerParams {
    pub space_id: String,
    pub server_id: String,
    pub enabled: bool,
}

/// `builtin-config.set-tool` enables or disables one tool of a built-in server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltinConfigSetToolParams {
    pub space_id: String,
    pub server_id: String,
    pub tool_name: String,
    pub enabled: bool,
}

/// `server-features.upsert` stores one discovered feature.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerFeaturesUpsertParams {
    pub feature: mcpmux_core::domain::ServerFeature,
}

/// `server-features.delete` removes one stored feature.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerFeaturesDeleteParams {
    pub id: String,
}

/// `servers.get-feature` reads one stored feature by id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersGetFeatureParams {
    pub id: String,
}

/// `servers.status` reports the runtime connection status of every server in a
/// Space, as the daemon's server manager sees it.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServersStatusParams {
    /// Space to report. `None` selects the default Space.
    #[serde(default)]
    pub space_id: Option<String>,
}

/// `servers.disconnect` closes a server's connection without disabling it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersDisconnectParams {
    #[serde(default)]
    pub space_id: Option<String>,
    pub server_id: String,
}

/// `outbound-oauth.list` lists the outbound OAuth registrations of a Space.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundOauthListParams {
    pub space_id: String,
}

/// `outbound-oauth.get` reads one outbound OAuth registration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundOauthGetParams {
    pub space_id: String,
    pub server_id: String,
}

/// `outbound-oauth.save` writes one outbound OAuth registration.
///
/// The domain type skips the client secret when serializing, so the wire
/// type carries it explicitly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundOauthSaveParams {
    pub registration: OutboundOauthWire,
}

/// The wire form of an outbound OAuth registration.
#[derive(Clone, Serialize, Deserialize)]
pub struct OutboundOauthWire {
    pub id: String,
    pub space_id: String,
    pub server_id: String,
    pub server_url: String,
    pub client_id: String,
    /// Sent on `outbound-oauth.save`. Reads always carry `null`: the secret
    /// stays in the daemon, which is the only process that talks to the
    /// authorization server. Saving `null` keeps the stored secret of the
    /// same client.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// On reads: whether a client secret is stored.
    #[serde(default)]
    pub has_client_secret: bool,
    #[serde(default)]
    pub client_secret_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl std::fmt::Debug for OutboundOauthWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        redacted_debug(f, "OutboundOauthWire", self, &["client_secret"])
    }
}

/// `outbound-oauth.delete` removes one outbound OAuth registration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundOauthDeleteParams {
    pub space_id: String,
    pub server_id: String,
}

/// `servers.list-full` returns the complete `InstalledServer` rows, including
/// the configured input values.
///
/// Unlike `servers.list`, which returns a redacted summary (keys only, never
/// secret values), this method is meant for the desktop app attached to the
/// daemon: it renders the configured inputs, so it needs the values. The
/// endpoint is local (peer-UID authenticated) and the caller already holds
/// the same privileges as the process that owns the data directory.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServersListFullParams {
    #[serde(default)]
    pub space_id: Option<String>,
}

/// `servers.get` returns one complete `InstalledServer` row by its id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersGetParams {
    pub id: String,
}

/// `servers.save` creates or replaces one `InstalledServer` row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersSaveParams {
    pub server: mcpmux_core::domain::InstalledServer,
    /// When set, write only these columns of the existing row (see
    /// [`server_fields`]) and leave the rest as the daemon has them, so a
    /// one-field change cannot undo a concurrent change to another field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
}

/// Column names `servers.save` accepts in `fields`.
pub mod server_fields {
    /// `oauth_connected`.
    pub const OAUTH_CONNECTED: &str = "oauth_connected";
    /// `input_values`.
    pub const INPUT_VALUES: &str = "input_values";
    /// `server_name` and `cached_definition`, written together.
    pub const CACHED_DEFINITION: &str = "cached_definition";
    /// `enabled`, as a flag only: nothing is connected or disconnected
    /// (`servers.enable` / `servers.disable` do that).
    pub const ENABLED: &str = "enabled";
}

/// `registry.list` lists the catalog available to install. `query` and
/// `category` are optional filters; `refresh` forces a registry fetch instead
/// of using the 5-minute cache.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistryListParams {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub refresh: bool,
}

/// `registry.search` is `registry.list` with a required `query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrySearchParams {
    pub query: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub refresh: bool,
}

/// `library.list` takes no parameters.
pub type LibraryListParams = Empty;

/// `library.save` creates or updates a reusable Private Library definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibrarySaveParams {
    pub definition: mcpmux_core::ServerDefinition,
    #[serde(default = "default_true")]
    pub propagate: bool,
}

fn default_true() -> bool {
    true
}

/// `library.delete` removes a Private Library definition by id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryDeleteParams {
    pub server_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersInspectParams {
    pub server_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersFeaturesParams {
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
    /// Restrict to one feature type (`tool`, `prompt`, `resource`).
    #[serde(default)]
    pub feature_type: Option<String>,
    /// Return the complete `ServerFeature` rows instead of the summary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersAddParams {
    /// Registry (or user-space) definition id.
    pub server_id: String,
    /// Target Space. When omitted the default Space is used.
    #[serde(default)]
    pub space_id: Option<String>,
    /// Registry definition inputs, e.g. credentials required at install time.
    #[serde(default)]
    pub inputs: std::collections::HashMap<String, String>,
    /// The definition's transport as shown to the user. When given, the
    /// install is refused if the current definition differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_transport: Option<serde_json::Value>,
}

/// `servers.create` creates a custom (user-space) server in a Space, writing it
/// into the Space's `<space_id>.json` file and syncing it into
/// `installed_servers`. Literal `env` and `headers` values are moved into
/// encrypted inputs.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ServersCreateParams {
    /// Custom server key/id (normalized into an MCP-safe lowercase id).
    pub server_id: String,
    /// Target Space. When omitted the default Space is used.
    #[serde(default)]
    pub space_id: Option<String>,
    /// Optional display name (defaults to `server_id`).
    #[serde(default)]
    pub name: Option<String>,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional short tool-prefix alias.
    #[serde(default)]
    pub alias: Option<String>,
    /// Optional icon (emoji or URL).
    #[serde(default)]
    pub icon: Option<String>,
    /// Stdio command to execute (mutually exclusive with `url`).
    #[serde(default)]
    pub command: Option<String>,
    /// Stdio command arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Stdio environment variables.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// HTTP endpoint URL (mutually exclusive with `command`).
    #[serde(default)]
    pub url: Option<String>,
    /// HTTP request headers.
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// Input values (for `${input:...}` placeholders).
    #[serde(default)]
    pub inputs: std::collections::HashMap<String, String>,
    /// Enable and connect the server immediately after creating it.
    #[serde(default)]
    pub enable: bool,
}

impl std::fmt::Debug for ServersCreateParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServersCreateParams")
            .field("server_id", &self.server_id)
            .field("space_id", &self.space_id)
            .field("name", &self.name)
            .field("alias", &self.alias)
            .field("command", &self.command)
            .field("args_len", &self.args.len())
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("url", &self.url.as_ref().map(|_| "<redacted>"))
            .field("header_keys", &self.headers.keys().collect::<Vec<_>>())
            .field("input_keys", &self.inputs.keys().collect::<Vec<_>>())
            .field("enable", &self.enable)
            .finish()
    }
}

/// `servers.configure` updates an installed server. Any omitted field is left
/// unchanged. `inputs`, `env` and `headers` are merged key by key into the
/// stored values: a string sets a key, `null` removes it, and keys not
/// mentioned are kept. `args` replaces the whole list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServersConfigureParams {
    /// Registry definition id (as used by `servers list`).
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
    #[serde(default)]
    pub inputs: Option<std::collections::HashMap<String, Option<String>>>,
    #[serde(default)]
    pub env: Option<std::collections::HashMap<String, Option<String>>>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub headers: Option<std::collections::HashMap<String, Option<String>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersTargetParams {
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersRemoveParams {
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
    /// Delete only the database row, as the repository's `uninstall` does,
    /// leaving the server's config-file entry, credentials and OAuth
    /// registration alone. The space-file sync uses this to move a row.
    /// Succeeds when the row is already gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub row_only: bool,
}

/// `servers.authenticate` starts the outbound OAuth flow for an installed
/// server and returns the authorization URL for the operator to open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServersAuthenticateParams {
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspacesListParams {
    #[serde(default)]
    pub space_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspacesBindParams {
    /// Absolute workspace root, or an arbitrary id key when
    /// `binding_type = "id"`.
    pub path: String,
    pub space_id: String,
    #[serde(default)]
    pub feature_set_ids: Vec<String>,
    /// `path` (default) or `id`.
    #[serde(default)]
    pub binding_type: Option<String>,
    /// Binding id. When a binding with this id exists it is updated in place
    /// (its root may change); otherwise the new binding gets this id. Omitted:
    /// the binding with the same root is updated, or a new id is minted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspacesUnbindParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientsListParams {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientsCreateParams {
    pub name: String,
    pub client_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientsDeleteParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsListParams {
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub level: Option<String>,
}

/// Delete a server's log files. The daemon closes its own writer first: a
/// client deleting them itself would leave the daemon appending to an
/// unlinked file (or, on Windows, fail on the open file).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsClearParams {
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigExportParams {
    /// One of `cursor`, `vscode`, `claude`.
    pub format: String,
    pub server_id: String,
    #[serde(default)]
    pub space_id: Option<String>,
    /// Resolve `${input:…}` values and include env/header/argument
    /// overrides verbatim. Off by default: the export then keeps the
    /// placeholders and shows overrides as `<redacted>`.
    #[serde(default)]
    pub include_secrets: bool,
}

/// `port.set` persists a custom gateway port. The daemon must be restarted for
/// the change to take effect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortSetParams {
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigValidateParams {
    /// Absolute path to a JSON file to validate.
    pub file: String,
}

/// `config.export-space` exports every server installed in a Space as a
/// portable `mcpServers` JSON document (transport only — no credentials).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigExportSpaceParams {
    #[serde(default)]
    pub space_id: Option<String>,
}

/// `config.import` loads an `mcpServers` JSON document into a Space. The write
/// is applied through the core user-space sync service, which performs a 3-way
/// diff and auto-enables new servers. A backup of the space file is written
/// first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigImportParams {
    /// Absolute path to the JSON file to import.
    pub file: String,
    #[serde(default)]
    pub space_id: Option<String>,
    /// Report what would change without writing.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfigParams {
    /// Absolute workspace root path.
    pub path: String,
    /// Client to emit the snippet for: `cursor`, `vscode`, or `claude`.
    pub client: String,
}

/// `events.subscribe` takes no parameters.
pub type EventsSubscribeParams = Empty;

// =============================================================================
// Response payloads
// =============================================================================

/// `status` response: process-level daemon metadata. Contains no secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub version: String,
    pub data_dir: String,
    pub gateway_url: String,
    pub port: u16,
    pub auth_disabled: bool,
    pub connected_servers: usize,
    pub enabled_servers: usize,
    /// Directory the daemon writes server logs to (`--log-dir`). Absent from
    /// daemons that predate it.
    #[serde(default)]
    pub log_dir: Option<String>,
    /// Level of the management surface the desktop app needs to attach (see
    /// [`ATTACH_API_VERSION`]). `0` for daemons that predate it.
    #[serde(default)]
    pub attach_api: u32,
    /// The external origin advertised in OAuth metadata
    /// (`--public-base-url`), when one is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
    /// The port comes from `--port`, so the `gateway.port` setting does not
    /// apply until the daemon is started without it.
    #[serde(default)]
    pub port_pinned: bool,
    /// The server registry the daemon reads (`--registry-url`,
    /// `MCPMUX_REGISTRY_URL`, or the default), so an attached client browses
    /// and installs from the same catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_url: Option<String>,
}

/// Level of the management surface a desktop app needs to attach to a daemon.
///
/// `PROTOCOL_VERSION` gates the envelope, and the daemon rejects any other
/// value, so it cannot move without breaking every older CLI. This is the
/// method-set level instead: a desktop refuses to attach to a daemon that
/// reports a lower value, rather than failing later with `unknown_method`.
pub const ATTACH_API_VERSION: u32 = 1;

/// What reads put in place of a stored secret: an installed server's secret
/// input values and its env, header and argument override values
/// (`servers.get`, `servers.list-full`), and every credential profile value
/// (`credential-profiles.get`).
///
/// Secrets stay in the daemon, as OAuth tokens do. A write that sends this
/// value back for a key keeps what is stored for it; a write that sends it
/// with nothing stored behind it, or text that merely contains it (someone
/// typed into a masked field), is refused. Argument overrides are a list, so
/// each carries its position and a tag of the list it was read from:
/// `<placeholder>#<index>@<tag>` stands for the stored argument at that
/// index, wherever the caller moved it, as long as the stored list has not
/// changed since the read.
pub const REDACTED_SECRET: &str =
    "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// Deserialize a field where "absent" and "null" mean different things:
/// absent → `None` (via `#[serde(default)]`), `null` → `Some(None)`,
/// a value → `Some(Some(value))`. Serde's default maps `null` to `None`.
fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// `servers.add` / `servers.configure` identify the installed row by its
/// stable id plus the registry server id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledServerRef {
    pub id: String,
    pub space_id: String,
    pub server_id: String,
    pub enabled: bool,
}

/// `servers.authenticate` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthUrlResponse {
    pub server_id: String,
    pub space_id: String,
    pub authorization_url: String,
}

/// `port.get` / `port.set` / `port.clear` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortResponse {
    /// Port persisted via `port.set`. `None` means the daemon falls back to
    /// [`mcpmux_core::DEFAULT_GATEWAY_PORT`] (45818).
    pub persisted_port: Option<u16>,
    /// Port the gateway is currently bound to in this running daemon. Equals
    /// `persisted_port` when set, otherwise the default.
    pub active_port: u16,
    /// Built-in default (always `mcpmux_core::DEFAULT_GATEWAY_PORT`).
    pub default_port: u16,
}

/// Severity of one `doctor` check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// Healthy.
    Ok,
    /// Non-fatal problem the operator should review.
    Warn,
    /// A condition that breaks operation.
    Fail,
    /// Not applicable in this deployment.
    Skip,
}

/// One diagnostic check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    /// Stable check id, e.g. `data_dir_lock`.
    pub id: String,
    pub status: CheckStatus,
    /// Human-readable result.
    pub message: String,
    /// Optional remediation hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// `doctor` response: the checks plus an overall verdict.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
    /// `true` when no check is `Fail`.
    pub healthy: bool,
}

/// `config.export` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigExportResponse {
    pub format: String,
    pub server_id: String,
    pub content: String,
}

/// `config.validate` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigValidateResponse {
    pub valid: bool,
    pub servers: Vec<String>,
    pub warnings: Vec<String>,
}

/// `config.export-space` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigExportSpaceResponse {
    pub space_id: String,
    /// Pretty-printed `{"mcpServers": {...}}` document.
    pub content: String,
    /// Number of servers included.
    pub server_count: usize,
}

/// `config.import` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigImportResponse {
    pub space_id: String,
    pub dry_run: bool,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    /// Backup path written before a non-dry-run import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    /// What each server in the document runs: its command line (stdio) or
    /// URL (HTTP), keyed by the document's server key. Shown before an
    /// import is confirmed.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub launches: std::collections::BTreeMap<String, String>,
    /// Env and header values stored encrypted as server inputs instead of
    /// in the Space file: input ids keyed by the document's server key.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub stored_as_inputs: std::collections::BTreeMap<String, Vec<String>>,
}

/// `workspace.config` response. The snippet includes the
/// `X-Mcpmux-Workspace` header when one is required.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfigResponse {
    pub path: String,
    pub client: String,
    pub content: String,
}

// =============================================================================
// Framing
// =============================================================================

/// Framing failure while reading or writing a control frame.
#[derive(Debug, Error)]
pub enum FrameError {
    #[error("control connection closed")]
    Closed,
    #[error("control frame exceeded {MAX_FRAME_LEN} bytes")]
    TooLarge,
    #[error("control frame was not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("control I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Serialize `value` as one newline-terminated JSON frame.
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<(), FrameError>
where
    W: tokio::io::AsyncWrite + Unpin,
    T: Serialize,
{
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    tokio::io::AsyncWriteExt::write_all(writer, &bytes).await?;
    tokio::io::AsyncWriteExt::flush(writer).await?;
    Ok(())
}

/// Read exactly one newline-terminated JSON frame. Rejects frames larger than
/// [`MAX_FRAME_LEN`] before buffering beyond the cap.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, FrameError>
where
    R: tokio::io::AsyncBufRead + Unpin,
    T: DeserializeOwned,
{
    let mut buf = Vec::new();
    loop {
        let available = tokio::io::AsyncBufReadExt::fill_buf(reader).await?;
        if available.is_empty() {
            return Err(FrameError::Closed);
        }
        if let Some(pos) = available.iter().position(|b| *b == b'\n') {
            if buf.len() + pos > MAX_FRAME_LEN {
                return Err(FrameError::TooLarge);
            }
            buf.extend_from_slice(&available[..pos]);
            tokio::io::AsyncBufReadExt::consume(reader, pos + 1);
            break;
        }
        if buf.len() + available.len() > MAX_FRAME_LEN {
            return Err(FrameError::TooLarge);
        }
        let len = available.len();
        buf.extend_from_slice(available);
        tokio::io::AsyncBufReadExt::consume(reader, len);
    }

    Ok(serde_json::from_slice(&buf)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_secrets_never_show_in_debug_output() {
        let credential: CredentialWire = serde_json::from_value(serde_json::json!({
            "space_id": "s", "server_id": "x", "credential_type": "access_token",
            "value": "tok-123-secret",
        }))
        .unwrap();
        let shown = format!("{credential:?}");
        assert!(!shown.contains("tok-123-secret"), "{shown}");
        assert!(shown.contains("access_token"), "{shown}");

        let oauth: OutboundOauthWire = serde_json::from_value(serde_json::json!({
            "id": "i", "space_id": "s", "server_id": "x", "server_url": "https://a",
            "client_id": "c", "client_secret": "cs-456-secret",
        }))
        .unwrap();
        let shown = format!("{oauth:?}");
        assert!(!shown.contains("cs-456-secret"), "{shown}");
        assert!(shown.contains("https://a"), "{shown}");
    }

    /// `spaces.update` must tell "leave the icon alone" (absent) from "clear
    /// it" (`null`); plain `Option` deserialization reads both as absent, so
    /// a cleared icon was silently kept.
    #[test]
    fn spaces_update_tells_clear_from_unchanged() {
        let parse =
            |v: serde_json::Value| -> SpacesUpdateParams { serde_json::from_value(v).unwrap() };
        let unchanged = parse(serde_json::json!({"space_id": "s"}));
        assert_eq!(unchanged.icon, None);
        assert_eq!(unchanged.description, None);

        let cleared =
            parse(serde_json::json!({"space_id": "s", "icon": null, "description": null}));
        assert_eq!(cleared.icon, Some(None));
        assert_eq!(cleared.description, Some(None));

        let set = parse(serde_json::json!({"space_id": "s", "icon": "rocket"}));
        assert_eq!(set.icon, Some(Some("rocket".to_string())));

        // And the client side sends the same three shapes.
        let wire = serde_json::to_value(&cleared).unwrap();
        assert!(wire["icon"].is_null() && wire.get("icon").is_some());
        let wire = serde_json::to_value(&unchanged).unwrap();
        assert!(wire.get("icon").is_none());
    }

    #[test]
    fn method_round_trips_through_wire_name() {
        for method in [
            Method::Ping,
            Method::Status,
            Method::SpacesList,
            Method::ServersAdd,
            Method::ServersCreate,
            Method::WorkspacesBind,
            Method::EventsSubscribe,
        ] {
            assert_eq!(Method::parse(method.as_str()), Some(method));
        }
        assert_eq!(Method::parse("nope.nope"), None);
    }

    #[test]
    fn every_method_round_trips_through_its_wire_name() {
        // A method that is missing from `as_str` or `parse` would be
        // unreachable over the wire: the daemon would answer
        // `unknown_method` to a client that sent a perfectly valid request.
        for method in ALL_METHODS {
            let wire = method.as_str();
            assert_eq!(
                Method::parse(wire),
                Some(*method),
                "{wire} does not round-trip through parse()"
            );
        }
    }

    #[test]
    fn wire_names_are_unique() {
        let mut names: Vec<&str> = ALL_METHODS.iter().map(|m| m.as_str()).collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(names.len(), total, "two methods share a wire name");
    }

    #[test]
    fn error_response_is_not_ok() {
        let response = ResponseEnvelope::error("r1", codes::NOT_FOUND, "missing");
        assert!(!response.ok);
        assert!(response.data.is_none());
        assert_eq!(response.error.unwrap().code, codes::NOT_FOUND);
    }

    #[tokio::test]
    async fn frames_round_trip() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: "abc".to_string(),
            method: "ping".to_string(),
            params: serde_json::json!({}),
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &request).await.unwrap();

        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(wire));
        let decoded: RequestEnvelope = read_frame(&mut reader).await.unwrap();
        assert_eq!(decoded.request_id, "abc");
        assert_eq!(decoded.method, "ping");
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected() {
        let mut wire = vec![b'a'; MAX_FRAME_LEN + 10];
        wire.push(b'\n');
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(wire));
        let result: Result<serde_json::Value, _> = read_frame(&mut reader).await;
        assert!(matches!(result, Err(FrameError::TooLarge)));
    }
}
