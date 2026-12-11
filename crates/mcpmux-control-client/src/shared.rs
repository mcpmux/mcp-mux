//! A [`ControlClient`] that can be shared across concurrent tasks.
//!
//! The control protocol is a single request/response channel per connection:
//! every request carries a `request_id` and the daemon answers in order. A
//! plain `ControlClient` therefore cannot be used from two places at once —
//! the desktop app issues management calls from many Tauri commands while a
//! background task holds the event subscription open.
//!
//! [`SharedControlClient`] keeps a small pool of connections instead of one:
//! each call checks out an idle connection (or dials a new one), so a slow
//! call such as `servers.enable` on a server that takes a minute to start
//! never holds up `servers.status` or `spaces.list` behind it. The event
//! stream gets its own connection.
//!
//! The daemon accepts multiple concurrent connections over the same endpoint
//! and authenticates each one by peer UID, so opening several connections
//! from the same process is expected and safe.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use mcpmux_control::{EventEnvelope, FrameError, Method};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::{resolve_socket_path, ControlClient};

/// Idle connections kept for reuse. Calls beyond this run on a connection
/// that is closed afterwards.
const MAX_IDLE: usize = 4;

/// How long dialing the daemon may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default time a call may take before the desktop gives up on it.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Time allowed for calls that connect MCP servers or reach the network
/// (an `npx` stdio server can take well over a minute on a cold cache).
const SLOW_CALL_TIMEOUT: Duration = Duration::from_secs(180);

/// Shared handle to a running daemon's control endpoint.
pub struct SharedControlClient {
    /// Idle connections, ready for the next call.
    ///
    /// Empty when the client has not dialed yet or the daemon went away;
    /// calls dial on demand, so the desktop can start while the daemon is
    /// stopped and recover once it is started again.
    idle: std::sync::Mutex<Vec<ControlClient>>,
    /// Path used to open connections; kept so the client can dial the daemon
    /// again after a restart or after the daemon was started from the
    /// desktop.
    socket: std::path::PathBuf,
}

impl SharedControlClient {
    /// Connect to the daemon and keep the connection for management calls.
    pub async fn connect(data_dir: Option<&Path>, socket: Option<&Path>) -> Result<Arc<Self>> {
        let socket = resolve_socket_path(data_dir, socket)?;
        let client = dial(&socket).await?;
        Ok(Arc::new(Self {
            idle: std::sync::Mutex::new(vec![client]),
            socket,
        }))
    }

    /// Build a client that dials on first use instead of now.
    ///
    /// This is what the desktop uses in attached mode: the app must start even
    /// when the daemon is stopped (so the UI can offer to start it), and every
    /// call simply fails until the daemon is reachable.
    pub fn connect_lazy(data_dir: Option<&Path>, socket: Option<&Path>) -> Result<Arc<Self>> {
        let socket = resolve_socket_path(data_dir, socket)?;
        Ok(Arc::new(Self {
            idle: std::sync::Mutex::new(Vec::new()),
            socket,
        }))
    }

    /// The control endpoint this client dials.
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Issue one management call and return the raw payload.
    ///
    /// The call runs on its own connection (an idle one or a fresh dial) and
    /// is bounded by a timeout. When a reused connection turns out to be dead
    /// — the daemon restarted, or was stopped and started — the call is sent
    /// again on a fresh connection, but only when that cannot run it twice:
    /// either the daemon never received the request, or the method only
    /// reads.
    pub async fn call(&self, method: Method, params: impl Serialize) -> Result<serde_json::Value> {
        let params = serde_json::to_value(params)?;

        let (client, reused) = match self.checkout() {
            Some(client) => (client, true),
            None => (dial(&self.socket).await?, false),
        };
        match self.call_on(client, method, params.clone()).await {
            Ok(value) => Ok(value),
            Err(failure) => {
                let retry =
                    reused && failure.transport && (!failure.delivered || is_read_only(method));
                if !retry {
                    return Err(failure.error);
                }
                // Every idle connection predates the same restart; drop them
                // rather than failing on each in turn.
                self.idle.lock().expect("idle pool poisoned").clear();
                let fresh = dial(&self.socket).await?;
                self.call_on(fresh, method, params)
                    .await
                    .map_err(|failure| failure.error)
            }
        }
    }

    /// Issue one management call and decode it into `T`.
    pub async fn call_typed<T: DeserializeOwned>(
        &self,
        method: Method,
        params: impl Serialize,
    ) -> Result<T> {
        let value = self.call(method, params).await?;
        serde_json::from_value(value).map_err(|e| {
            anyhow!(
                "daemon returned an unexpected shape for {}: {e}",
                method.as_str()
            )
        })
    }

    /// Open a second connection and stream events from it.
    ///
    /// The returned future runs until the daemon closes the connection. It is
    /// meant to be spawned on its own task; a dropped subscriber does not
    /// affect the management calls.
    pub async fn subscribe<F>(&self, on_event: F) -> Result<()>
    where
        F: FnMut(&EventEnvelope),
    {
        self.subscribe_ready(|| {}, on_event).await
    }

    /// [`subscribe`](Self::subscribe), calling `on_ready` once the daemon
    /// has acknowledged the subscription.
    pub async fn subscribe_ready<R, F>(&self, on_ready: R, on_event: F) -> Result<()>
    where
        R: FnOnce(),
        F: FnMut(&EventEnvelope),
    {
        // The socket path was already resolved, so pass it as the explicit
        // endpoint: on Windows the daemon expects a Named Pipe path, and on
        // Unix re-resolving against a data dir would be wrong.
        let mut client = dial(&self.socket).await?;
        client.subscribe_ready(on_ready, on_event).await
    }

    /// Take an idle connection, if there is one.
    fn checkout(&self) -> Option<ControlClient> {
        self.idle.lock().expect("idle pool poisoned").pop()
    }

    /// Return a healthy connection to the pool.
    fn checkin(&self, client: ControlClient) {
        let mut idle = self.idle.lock().expect("idle pool poisoned");
        if idle.len() < MAX_IDLE {
            idle.push(client);
        }
    }

    /// Run one call on `client`, returning the connection to the pool when
    /// it is still in a known state.
    async fn call_on(
        &self,
        mut client: ControlClient,
        method: Method,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, CallFailure> {
        let limit = call_timeout(method);
        let exchange = async {
            let request_id =
                client
                    .send_request(method, params)
                    .await
                    .map_err(|e| CallFailure {
                        transport: is_transport_error(&e),
                        delivered: false,
                        error: e,
                    })?;
            client
                .read_response(&request_id)
                .await
                .map_err(|e| CallFailure {
                    transport: is_transport_error(&e),
                    delivered: true,
                    error: e,
                })
        };
        match tokio::time::timeout(limit, exchange).await {
            Ok(Ok(value)) => {
                self.checkin(client);
                Ok(value)
            }
            Ok(Err(failure)) => {
                // A daemon refusal leaves the connection in sync; anything
                // else (dead socket, desync) means it must not be reused.
                if crate::DaemonError::of(&failure.error).is_some() {
                    self.checkin(client);
                }
                Err(failure)
            }
            // The response may still arrive later and would desync the next
            // call on this connection, so the connection is dropped.
            Err(_) => Err(CallFailure {
                transport: false,
                delivered: true,
                error: anyhow!(
                    "the McpMux daemon did not answer {} within {}s",
                    method.as_str(),
                    limit.as_secs()
                ),
            }),
        }
    }
}

/// A failed call, with what the retry policy needs to know about it.
struct CallFailure {
    error: anyhow::Error,
    /// The connection itself failed (as opposed to the daemon refusing).
    transport: bool,
    /// The request reached the daemon, which may have acted on it.
    delivered: bool,
}

/// Dial the daemon, bounded by [`CONNECT_TIMEOUT`].
async fn dial(socket: &Path) -> Result<ControlClient> {
    tokio::time::timeout(CONNECT_TIMEOUT, ControlClient::connect(None, Some(socket)))
        .await
        .map_err(|_| {
            anyhow!(
                "the McpMux daemon on {} did not accept a connection within {}s",
                socket.display(),
                CONNECT_TIMEOUT.as_secs()
            )
        })?
}

/// How long `method` may take.
fn call_timeout(method: Method) -> Duration {
    match method {
        // These connect MCP servers, run OAuth discovery, or fetch the
        // registry.
        Method::ServersEnable
        | Method::ServersAuthenticate
        | Method::ServersAdd
        | Method::ServersCreate
        | Method::ServersConfigure
        | Method::ServersInspect
        | Method::RegistryList
        | Method::RegistrySearch
        | Method::CredentialProfilesSave
        | Method::CredentialProfilesDelete
        // A private-library change reconnects every server installed from
        // the definition, one after another.
        | Method::LibrarySave
        | Method::LibraryDelete
        // Waits for the Space-file lock (up to 20 s) before removing.
        | Method::ServersRemove
        | Method::ConfigImport
        | Method::Doctor => SLOW_CALL_TIMEOUT,
        _ => CALL_TIMEOUT,
    }
}

/// Whether `method` only reads, so running it twice is harmless.
fn is_read_only(method: Method) -> bool {
    matches!(
        method,
        Method::Ping
            | Method::Status
            | Method::Health
            | Method::SpacesList
            | Method::SpacesGet
            | Method::BaseDirsList
            | Method::FeatureSetsList
            | Method::FeatureSetsGet
            | Method::ServersList
            | Method::ServersListFull
            | Method::ServersGet
            | Method::ServersFeatures
            | Method::ServersGetFeature
            | Method::ServersStatus
            | Method::LibraryList
            | Method::WorkspacesList
            | Method::ClientsList
            | Method::LogsList
            | Method::ConfigExport
            | Method::ConfigExportSpace
            | Method::ConfigValidate
            | Method::WorkspaceConfig
            | Method::PortGet
            | Method::SettingsGet
            | Method::SettingsList
            | Method::CredentialsList
            | Method::CredentialsGet
            | Method::CredentialProfilesList
            | Method::CredentialProfilesGet
            | Method::CredentialProfilesUsageCount
            | Method::BuiltinConfigGet
            | Method::OutboundOauthList
            | Method::OutboundOauthGet
            | Method::LegacyClientsList
    )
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
        if cause.downcast_ref::<crate::DaemonError>().is_some() {
            return false;
        }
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
    // the message so those still count as a dead connection.
    let msg = err.to_string().to_lowercase();
    msg.contains("broken pipe")
        || msg.contains("connection reset")
        || msg.contains("daemon closed the control connection")
        || msg.contains("control connection closed")
}

#[cfg(test)]
mod tests {
    use super::{call_timeout, is_read_only, is_transport_error, CALL_TIMEOUT};
    use mcpmux_control::{Method, ALL_METHODS};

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

    #[test]
    fn a_daemon_refusal_is_not_a_transport_error_even_if_it_mentions_one() {
        let err = anyhow::Error::from(crate::DaemonError {
            code: "conflict".to_string(),
            message: "upstream: connection reset by peer".to_string(),
        });
        assert!(!is_transport_error(&err));
    }

    #[test]
    fn writes_are_never_retried_after_delivery() {
        // A write retried after the daemon may have run it can duplicate it
        // (two Spaces, two API keys).
        for method in [
            Method::SpacesCreate,
            Method::ClientsCreate,
            Method::ServersEnable,
            Method::ServersAuthenticate,
            Method::FeatureSetsSave,
            Method::CredentialsSave,
            Method::EventsSubscribe,
        ] {
            assert!(
                !is_read_only(method),
                "{} must not be retried",
                method.as_str()
            );
        }
    }

    #[test]
    fn read_only_methods_have_read_names() {
        // Guards the hand-written list: anything marked read-only must look
        // like a read.
        for method in ALL_METHODS.iter().copied().filter(|m| is_read_only(*m)) {
            let name = method.as_str();
            let verb = name.rsplit('.').next().unwrap_or(name);
            assert!(
                matches!(
                    verb,
                    "list"
                        | "get"
                        | "status"
                        | "health"
                        | "ping"
                        | "features"
                        | "list-full"
                        | "get-feature"
                        | "export"
                        | "export-space"
                        | "validate"
                        | "usage-count"
                ) || name == "workspace.config",
                "{name} is marked read-only"
            );
        }
    }

    #[test]
    fn connecting_calls_get_the_long_timeout() {
        assert!(call_timeout(Method::ServersEnable) > CALL_TIMEOUT);
        assert!(call_timeout(Method::ServersAuthenticate) > CALL_TIMEOUT);
        assert_eq!(call_timeout(Method::SpacesList), CALL_TIMEOUT);
    }
}
