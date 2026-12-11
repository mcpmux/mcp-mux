//! Socket-backed repository implementations.
//!
//! Each repository here mirrors one trait from [`mcpmux_core::repository`]
//! and forwards every call to the running daemon over the control protocol.
//! The daemon stays the single writer of the data directory; the desktop app
//! becomes an ordinary client of it.
//!
//! The pattern for every method is the same:
//!
//! 1. build the params struct the protocol expects,
//! 2. call the matching [`Method`],
//! 3. decode the payload into the domain type.
//!
//! Methods the protocol does not expose yet are implemented as *unsupported*
//! and return a clear error rather than silently doing the wrong thing.

use anyhow::{anyhow, bail, Result};
use mcpmux_control::Method;
use serde::de::DeserializeOwned;
use serde::Serialize;
use uuid::Uuid;

use crate::SharedControlClient;

pub mod app_settings;
pub mod client;
pub mod credential;
pub mod credential_profile;
pub mod feature_set;
pub mod installed_server;
pub mod outbound_oauth;
pub mod server_feature;
pub mod space;
pub mod space_base_dir;
pub mod space_builtin_config;
pub mod storage_server_feature;
pub mod workspace_binding;

pub use app_settings::RemoteAppSettingsRepository;
pub use client::RemoteInboundMcpClientRepository;
pub use credential::RemoteCredentialRepository;
pub use credential_profile::RemoteCredentialProfileRepository;
pub use feature_set::RemoteFeatureSetRepository;
pub use installed_server::RemoteInstalledServerRepository;
pub use outbound_oauth::RemoteOutboundOAuthRepository;
pub use server_feature::RemoteServerFeatureRepository;
pub use space::RemoteSpaceRepository;
pub use space_base_dir::RemoteSpaceBaseDirRepository;
pub use space_builtin_config::RemoteSpaceBuiltinConfigRepository;
pub use storage_server_feature::RemoteStorageServerFeatureRepository;
pub use workspace_binding::RemoteWorkspaceBindingRepository;

/// Error raised when a repository operation has no control-protocol method yet.
pub fn unsupported(what: &str) -> anyhow::Error {
    anyhow!("{what} is not exposed by the McpMux control protocol yet")
}

/// Helper around a [`SharedControlClient`] that keeps the call sites short.
#[derive(Clone)]
pub struct Remote {
    client: std::sync::Arc<SharedControlClient>,
}

impl Remote {
    /// Wrap a shared control client.
    pub fn new(client: std::sync::Arc<SharedControlClient>) -> Self {
        Self { client }
    }

    /// The underlying shared client.
    pub fn client(&self) -> &std::sync::Arc<SharedControlClient> {
        &self.client
    }

    /// Call one method and decode the payload.
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        params: impl Serialize,
    ) -> Result<T> {
        self.client.call_typed(method, params).await
    }

    /// Call a single-row read: `Ok(None)` when the daemon reports the row
    /// missing (`not_found`) or answers `null`, as the repository traits
    /// expect from `get`.
    pub async fn call_optional<T: DeserializeOwned>(
        &self,
        method: Method,
        params: impl Serialize,
    ) -> Result<Option<T>> {
        match self.client.call(method, params).await {
            Ok(value) => decode_option(value),
            Err(err) if crate::DaemonError::is_not_found(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Call one method and decode the payload into `Vec<T>`.
    ///
    /// The protocol wraps collections in a named field for some methods and
    /// returns a bare array for others; this helper accepts both shapes.
    pub async fn call_list<T: DeserializeOwned>(
        &self,
        method: Method,
        params: impl Serialize,
    ) -> Result<Vec<T>> {
        let value = self.client.call(method, params).await?;
        decode_list(value)
    }
}

/// Decode a collection payload that may be a bare array or a single-key
/// object wrapping one.
pub fn decode_list<T: DeserializeOwned>(value: serde_json::Value) -> Result<Vec<T>> {
    match value {
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(serde_json::from_value(item)?);
            }
            Ok(out)
        }
        serde_json::Value::Object(map) if map.len() == 1 => {
            let only = map.into_iter().next().expect("len checked");
            match only.1 {
                serde_json::Value::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(serde_json::from_value(item)?);
                    }
                    Ok(out)
                }
                serde_json::Value::Null => Ok(Vec::new()),
                other => Ok(vec![serde_json::from_value(other)?]),
            }
        }
        serde_json::Value::Null => Ok(Vec::new()),
        other => Ok(vec![serde_json::from_value(other)?]),
    }
}

/// Decode an optional single value: `null` and `{}` both mean "absent".
pub fn decode_option<T: DeserializeOwned>(value: serde_json::Value) -> Result<Option<T>> {
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Object(ref map) if map.is_empty() => Ok(None),
        other => Ok(Some(serde_json::from_value(other)?)),
    }
}

/// Format a UUID for the wire.
pub fn uuid_str(id: &Uuid) -> String {
    id.to_string()
}

/// Parse a UUID coming back from the daemon.
pub fn parse_uuid(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id).map_err(|e| anyhow!("invalid id '{id}': {e}"))
}

/// Fail with a clear message when a required protocol method is missing.
pub fn require_method(method: Method) -> Result<()> {
    bail!("method {} is not implemented", method.as_str())
}
