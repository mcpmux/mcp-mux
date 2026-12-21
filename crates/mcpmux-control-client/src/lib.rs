//! Async client for the McpMux daemon control protocol.
//!
//! This is the client half of [`mcpmux_control`], extracted from the operator
//! CLI so that any front-end can drive a running `mcpmuxd` instead of opening
//! the SQLite database directly.
//!
//! The desktop app uses this to *attach* to a daemon that already owns the
//! data directory. That matters because the daemon holds an exclusive lock on
//! the data directory and keeps live gateway state (stdio pools, in-flight
//! OAuth, compiled FeatureSets) in memory: two processes writing the same
//! database would diverge from that in-memory state. With the daemon as the
//! single writer, the desktop app is just another client — it reads and
//! writes through the same protocol the CLI uses, and receives the same
//! `DomainEvent` stream, so a change made in either place shows up in the
//! other.
//!
//! Transport is a Unix domain socket on Unix and a Named Pipe on Windows,
//! matching the daemon's own endpoint. The daemon authenticates the peer by
//! UID; this client refuses to talk to an endpoint served by another user.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use mcpmux_control::{
    read_frame, write_frame, EventEnvelope, Method, RequestEnvelope, ResponseEnvelope,
    PROTOCOL_VERSION,
};
use serde::Serialize;
use tokio::io::BufReader;

pub mod repositories;
pub mod shared;

pub use shared::SharedControlClient;

#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
use tokio::net::UnixStream;

#[cfg(windows)]
use tokio::io::{ReadHalf, WriteHalf};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Refuse a socket served by another user than `own_uid`.
#[cfg(unix)]
fn check_peer_uid(path: &Path, peer_uid: u32, own_uid: u32) -> Result<()> {
    if peer_uid != own_uid {
        bail!(
            "{} is served by another user (uid {}); refusing to use it",
            path.display(),
            peer_uid
        );
    }
    Ok(())
}

/// Open the control pipe, retrying while every server instance is momentarily
/// busy (`ERROR_PIPE_BUSY`, os error 231). That state is transient by design on
/// Windows: the daemon creates a fresh instance right after accepting a client.
/// Any other error (e.g. the pipe does not exist) is returned immediately.
#[cfg(windows)]
async fn open_pipe_with_retry(path: &str) -> std::io::Result<NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut attempts = 0;
    loop {
        match ClientOptions::new().open(path) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 40 => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The daemon answered, and refused the request.
///
/// Displays as `<code>: <message>`, the form the CLI prints. Match on
/// [`DaemonError::code`] (one of [`mcpmux_control::codes`]) rather than on the
/// text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DaemonError {}

impl DaemonError {
    /// The daemon error carried by `err`, if the daemon is what refused.
    pub fn of(err: &anyhow::Error) -> Option<&DaemonError> {
        err.chain()
            .find_map(|cause| cause.downcast_ref::<DaemonError>())
    }

    /// Whether `err` is the daemon reporting that the target does not exist.
    pub fn is_not_found(err: &anyhow::Error) -> bool {
        Self::of(err).is_some_and(|e| e.code == mcpmux_control::codes::NOT_FOUND)
    }
}

/// Connected control-socket or Named Pipe client.
pub struct ControlClient {
    #[cfg(unix)]
    reader: BufReader<OwnedReadHalf>,
    #[cfg(unix)]
    writer: OwnedWriteHalf,
    #[cfg(windows)]
    reader: BufReader<ReadHalf<NamedPipeClient>>,
    #[cfg(windows)]
    writer: WriteHalf<NamedPipeClient>,
    /// Pid of the process serving the endpoint, when the OS reports it.
    peer_pid: Option<i32>,
}

impl ControlClient {
    /// Connect to the daemon socket on Unix or Named Pipe on Windows.
    #[cfg(unix)]
    pub async fn connect(data_dir: Option<&Path>, socket: Option<&Path>) -> Result<Self> {
        let path = resolve_socket_path(data_dir, socket)?;
        let stream = UnixStream::connect(&path).await.with_context(|| {
            format!(
                "cannot reach the McpMux daemon on {} — is mcpmuxd running? \
                 (start it with: systemctl --user start mcpmux.service)",
                path.display()
            )
        })?;
        // Only talk to a daemon run by this user: a socket elsewhere (a shared
        // `--socket` path, a planted file) could otherwise collect our
        // requests and steer `daemon restart` at any pid.
        let peer = stream
            .peer_cred()
            .with_context(|| format!("cannot identify the process behind {}", path.display()))?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        check_peer_uid(&path, peer.uid(), uid)?;
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            peer_pid: peer.pid(),
        })
    }

    /// Connect to the daemon Named Pipe on Windows.
    #[cfg(windows)]
    pub async fn connect(data_dir: Option<&Path>, socket: Option<&Path>) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;

        let path = resolve_socket_path(data_dir, socket)?;
        let path_str = path.to_str().ok_or_else(|| {
            anyhow::anyhow!("control pipe path is not valid utf-8: {}", path.display())
        })?;
        let client = open_pipe_with_retry(path_str).await.with_context(|| {
            format!(
                "cannot reach the McpMux daemon on {} — is mcpmuxd running?",
                path.display()
            )
        })?;

        // Refuse pipes owned or served by another local user: `\\.\pipe\` is a
        // machine-wide namespace, so a squatted pipe could otherwise steal
        // plaintext secrets or spoof daemon responses.
        mcpmux_control::windows_pipe::verify_handle_owner(client.as_raw_handle())
            .with_context(|| format!("refusing to use control pipe {}", path.display()))?;
        let server_pid =
            mcpmux_control::windows_pipe::get_named_pipe_server_pid(client.as_raw_handle())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot identify the process behind {} — refusing to connect",
                        path.display()
                    )
                })?;
        mcpmux_control::windows_pipe::verify_process_owner(server_pid).with_context(|| {
            format!(
                "control pipe {} is served by another user — refusing to connect",
                path.display()
            )
        })?;

        let peer_pid = i32::try_from(server_pid).ok();
        let (read_half, write_half) = tokio::io::split(client);
        Ok(Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            peer_pid,
        })
    }

    /// Pid of the process serving the endpoint, when the OS reports it.
    pub fn peer_pid(&self) -> Option<i32> {
        self.peer_pid
    }

    /// Send one request and decode the response, mapping daemon errors to
    /// [`DaemonError`]s tagged with the stable wire code.
    pub async fn call(
        &mut self,
        method: Method,
        params: impl Serialize,
    ) -> Result<serde_json::Value> {
        let request_id = self
            .send_request(method, serde_json::to_value(params)?)
            .await?;
        self.read_response(&request_id).await
    }

    /// Write one request frame and return its id.
    ///
    /// When this fails the daemon has not received a complete request, so
    /// nothing ran: a caller may safely send it again on a new connection.
    pub(crate) async fn send_request(
        &mut self,
        method: Method,
        params: serde_json::Value,
    ) -> Result<String> {
        let request_id = next_request_id();
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: request_id.clone(),
            method: method.as_str().to_string(),
            params,
        };
        write_frame(&mut self.writer, &request).await?;
        Ok(request_id)
    }

    /// Read the response to the request `request_id`.
    pub(crate) async fn read_response(&mut self, request_id: &str) -> Result<serde_json::Value> {
        let response: ResponseEnvelope = read_frame(&mut self.reader)
            .await
            .context("daemon closed the control connection")?;

        if response.request_id != request_id {
            bail!(
                "control protocol desync: expected response {}, got {}",
                request_id,
                response.request_id
            );
        }

        if !response.ok {
            let error = response.error.unwrap_or(mcpmux_control::ErrorBody {
                code: mcpmux_control::codes::INTERNAL.to_string(),
                message: "unknown daemon error".to_string(),
            });
            return Err(DaemonError {
                code: error.code,
                message: error.message,
            }
            .into());
        }

        Ok(response.data.unwrap_or(serde_json::Value::Null))
    }

    /// Send one request and decode the response into `T`.
    ///
    /// Convenience wrapper over [`Self::call`] for the common case where the
    /// daemon returns a single typed value.
    pub async fn call_typed<T: serde::de::DeserializeOwned>(
        &mut self,
        method: Method,
        params: impl Serialize,
    ) -> Result<T> {
        let value = self.call(method, params).await?;
        serde_json::from_value(value).with_context(|| {
            format!(
                "daemon returned an unexpected shape for {}",
                method.as_str()
            )
        })
    }

    /// Subscribe to the daemon event stream, invoking `on_event` for each
    /// event until the daemon disconnects or the process is interrupted.
    pub async fn subscribe<F>(&mut self, on_event: F) -> Result<()>
    where
        F: FnMut(&EventEnvelope),
    {
        self.subscribe_ready(|| {}, on_event).await
    }

    /// [`subscribe`](Self::subscribe), calling `on_ready` once the daemon
    /// has acknowledged: from then on no event is missed. A caller that
    /// re-reads state there sees everything that happened while it was not
    /// subscribed.
    pub async fn subscribe_ready<R, F>(&mut self, on_ready: R, mut on_event: F) -> Result<()>
    where
        R: FnOnce(),
        F: FnMut(&EventEnvelope),
    {
        let request_id = next_request_id();
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: request_id.clone(),
            method: Method::EventsSubscribe.as_str().to_string(),
            params: serde_json::json!({}),
        };
        write_frame(&mut self.writer, &request).await?;

        let ack: ResponseEnvelope = read_frame(&mut self.reader)
            .await
            .context("daemon closed the control connection")?;
        if !ack.ok {
            let message = ack
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "unknown error".to_string());
            bail!("events.subscribe failed: {message}");
        }
        on_ready();

        loop {
            let envelope: EventEnvelope = match read_frame(&mut self.reader).await {
                Ok(envelope) => envelope,
                Err(mcpmux_control::FrameError::Closed) => return Ok(()),
                Err(e) => bail!("event stream error: {e}"),
            };
            on_event(&envelope);
        }
    }
}

/// Resolve the socket or pipe path the same way the daemon does.
pub fn resolve_socket_path(data_dir: Option<&Path>, socket: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = socket {
        #[cfg(windows)]
        {
            return normalize_windows_pipe_path(path);
        }
        #[cfg(not(windows))]
        return Ok(path.to_path_buf());
    }
    // Same resolution as the daemon's RuntimeBuilder, so the per-data-dir
    // socket path matches.
    let data_dir =
        mcpmux_runtime::resolve_data_dir(data_dir).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(mcpmux_runtime::control_socket_path(&data_dir))
}

#[cfg(any(windows, test))]
fn normalize_windows_pipe_path(path: &Path) -> Result<PathBuf> {
    let raw = path.to_string_lossy().replace('/', "\\");
    let lower = raw.to_ascii_lowercase();
    let name = lower
        .strip_prefix(r"\\.\pipe\")
        .map(|_| &raw[r"\\.\pipe\".len()..])
        .unwrap_or(raw.as_str());
    if name.is_empty()
        || name.contains('\0')
        || name
            .split('\\')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        bail!("invalid Windows named pipe path: {}", path.display());
    }
    Ok(PathBuf::from(format!(r"\\.\pipe\{name}")))
}

fn next_request_id() -> String {
    let n = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}", std::process::id(), n)
}

#[cfg(all(test, unix))]
mod peer_tests {
    use super::check_peer_uid;
    use std::path::Path;

    #[test]
    fn a_socket_served_by_another_user_is_refused() {
        let path = Path::new("/run/user/1000/mcpmux/control.sock");
        assert!(check_peer_uid(path, 1000, 1000).is_ok());
        let err = check_peer_uid(path, 0, 1000).unwrap_err();
        assert!(err.to_string().contains("another user"), "{err}");
    }
}

#[cfg(test)]
mod windows_pipe_path_tests {
    use super::normalize_windows_pipe_path;
    use std::path::{Path, PathBuf};

    #[test]
    fn normalizes_short_prefixed_and_mixed_case_pipe_names() {
        assert_eq!(
            normalize_windows_pipe_path(Path::new("mcpmux-1234")).unwrap(),
            PathBuf::from(r"\\.\pipe\mcpmux-1234")
        );
        assert_eq!(
            normalize_windows_pipe_path(Path::new(r"\\.\PIPE\mcpmux-1234")).unwrap(),
            PathBuf::from(r"\\.\pipe\mcpmux-1234")
        );
        assert_eq!(
            normalize_windows_pipe_path(Path::new("//./pipe/mcpmux-1234")).unwrap(),
            PathBuf::from(r"\\.\pipe\mcpmux-1234")
        );
        assert!(normalize_windows_pipe_path(Path::new("")).is_err());
        assert!(normalize_windows_pipe_path(Path::new(r"\\.\pipe\")).is_err());
        assert!(normalize_windows_pipe_path(Path::new(r"..\escape")).is_err());
    }
}
