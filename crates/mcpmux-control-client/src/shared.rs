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
use mcpmux_control::{EventEnvelope, FrameError, Method};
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
    ///
    /// If the daemon restarted, the persistent connection is dead and every
    /// call would fail with a broken pipe. Detect that, dial a fresh
    /// connection and retry once, so the desktop recovers on its own instead
    /// of staying broken until the app is relaunched.
    pub async fn call(&self, method: Method, params: impl Serialize) -> Result<serde_json::Value> {
        let params = serde_json::to_value(params)?;
        let mut client = self.requests.lock().await;
        match client.call(method, &params).await {
            Ok(value) => Ok(value),
            Err(err) if is_transport_error(&err) => {
                // The request may or may not have reached the daemon before
                // the connection dropped. Retrying is the pragmatic choice:
                // a control call failing this way almost always means the
                // socket was already gone, and the alternative is a desktop
                // that stays broken after every daemon restart.
                *client = ControlClient::connect(None, Some(self.socket.as_path())).await?;
                client.call(method, &params).await
            }
            Err(err) => Err(err),
        }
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

/// Whether an error means the control connection itself is gone, as opposed to
/// the daemon rejecting a well-formed request.
fn is_transport_error(err: &anyhow::Error) -> bool {
    use std::io::ErrorKind;

    fn gone(kind: ErrorKind) -> bool {
        matches!(
            kind,
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::UnexpectedEof
                | ErrorKind::NotConnected
        )
    }

    for cause in err.chain() {
        if let Some(frame) = cause.downcast_ref::<FrameError>() {
            return match frame {
                FrameError::Closed => true,
                FrameError::Io(e) => gone(e.kind()),
                FrameError::TooLarge | FrameError::Json(_) => false,
            };
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if gone(io.kind()) {
                return true;
            }
        }
    }

    // Some call sites wrap the framing error in a context string; fall back to
    // the message so those still trigger a reconnect.
    let msg = err.to_string().to_lowercase();
    msg.contains("broken pipe")
        || msg.contains("connection reset")
        || msg.contains("daemon closed the control connection")
        || msg.contains("control connection closed")
}

#[cfg(test)]
mod tests {
    use super::is_transport_error;

    #[test]
    fn a_broken_pipe_is_a_transport_error() {
        let err = anyhow::Error::from(mcpmux_control::FrameError::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "Broken pipe (os error 32)",
        )));
        assert!(is_transport_error(&err));
    }

    #[test]
    fn a_closed_connection_is_a_transport_error() {
        let err = anyhow::Error::from(mcpmux_control::FrameError::Closed);
        assert!(is_transport_error(&err));
    }

    #[test]
    fn a_protocol_rejection_is_not_a_transport_error() {
        let err = anyhow::anyhow!("unknown method 'nope.nope'");
        assert!(!is_transport_error(&err));
    }
}
