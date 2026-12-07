//! A [`ControlClient`] that can be shared across concurrent tasks.
//!
//! The control protocol is a single request/response channel: every request
//! carries a `request_id` and the daemon answers in order. A plain
//! `ControlClient` therefore cannot be used from two places at once — the
//! desktop app issues management calls from many Tauri commands while a
//! background task holds the event subscription open.
//!
//! [`SharedControlClient`] solves that by splitting the connection into two
//! halves:
//!
//! * a **request** half, guarded by a mutex, used for management calls;
//! * an **event** half, owned by the subscriber task.
//!
//! The daemon accepts multiple concurrent connections over the same endpoint
//! and authenticates each one by peer UID, so opening a second connection
//! from the same process is expected and safe.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use mcpmux_control::{EventEnvelope, Method};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::Mutex;

use crate::{resolve_socket_path, ControlClient};

/// Shared handle to a running daemon's control endpoint.
pub struct SharedControlClient {
    /// Serializes management calls: the request half is one channel.
    requests: Mutex<ControlClient>,
    /// Path used to open the event connection; kept so the subscriber can
    /// dial the daemon again after a reconnect.
    socket: std::path::PathBuf,
}

impl SharedControlClient {
    /// Connect to the daemon and keep the connection for management calls.
    pub async fn connect(data_dir: Option<&Path>, socket: Option<&Path>) -> Result<Arc<Self>> {
        let client = ControlClient::connect(data_dir, socket).await?;
        let socket = resolve_socket_path(data_dir, socket)?;
        Ok(Arc::new(Self {
            requests: Mutex::new(client),
            socket,
        }))
    }

    /// Issue one management call and return the raw payload.
    pub async fn call(&self, method: Method, params: impl Serialize) -> Result<serde_json::Value> {
        let mut client = self.requests.lock().await;
        client.call(method, params).await
    }

    /// Issue one management call and decode it into `T`.
    pub async fn call_typed<T: DeserializeOwned>(
        &self,
        method: Method,
        params: impl Serialize,
    ) -> Result<T> {
        let value = self.call(method, params).await?;
        serde_json::from_value(value).map_err(Into::into)
    }

    /// Open a second connection and stream events from it.
    ///
    /// The returned future runs until the daemon closes the connection. It is
    /// meant to be spawned on its own task; a dropped subscriber does not
    /// affect the management channel.
    pub async fn subscribe<F>(&self, on_event: F) -> Result<()>
    where
        F: FnMut(&EventEnvelope),
    {
        // The socket path was already resolved, so pass it as the explicit
        // endpoint: on Windows the daemon expects a Named Pipe path, and on
        // Unix re-resolving against a data dir would be wrong.
        let mut client = ControlClient::connect(None, Some(self.socket.as_path())).await?;
        client.subscribe(on_event).await
    }
}
