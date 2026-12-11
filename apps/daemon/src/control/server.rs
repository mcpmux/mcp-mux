//! Control-socket / Named Pipe server for mcpmuxd.
//!
//! On Unix, binds `$XDG_RUNTIME_DIR/mcpmux/<data-dir-id>/control.sock` (`0700` directory, `0600`
//! socket), authenticates the connecting peer by Unix UID, and serves the
//! versioned JSON protocol in `mcpmux-control`.
//!
//! On Windows, binds `\\.\pipe\mcpmux-<data-dir-id>` as a local Named Pipe with
//! `PIPE_REJECT_REMOTE_CLIENTS` and an explicit protected owner-only DACL
//! (`O:<user_sid>D:P(A;;GA;;;<user_sid>)`, `bInheritHandle = FALSE`), and
//! verifies each peer's process owner SID. The transport is never exposed over
//! the network; it is a local, single-user IPC surface only.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mcpmux_control::{
    codes, read_frame, write_frame, EventEnvelope, Method, RequestEnvelope, ResponseEnvelope,
    PROTOCOL_VERSION,
};
use tokio::io::BufReader;
use tracing::{debug, info, warn};

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

use super::handlers::dispatch;
use super::ControlState;

/// A running control-socket/pipe listener. Dropping it removes the socket file on Unix.
pub struct ControlServer {
    socket_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(windows)]
fn create_owner_only_pipe(pipe_name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let mut sa = mcpmux_control::windows_pipe::OwnerOnlySecurityAttributes::new()?;
    let mut opts = ServerOptions::new();
    if first {
        opts.first_pipe_instance(true);
    }
    // SAFETY: `sa.as_raw_mut()` points to a valid `SECURITY_ATTRIBUTES` struct
    // whose security descriptor stays alive for the duration of `CreateNamedPipeW`.
    unsafe { opts.create_with_security_attributes_raw(pipe_name, sa.as_raw_mut()) }
}

impl ControlServer {
    /// Bind the socket or pipe and start accepting connections.
    ///
    /// Fails when another live daemon already owns the endpoint. A leftover
    /// Unix socket file from an unclean shutdown (connect fails) is replaced.
    #[cfg(unix)]
    pub async fn spawn(state: Arc<ControlState>) -> anyhow::Result<Self> {
        let dir = mcpmux_runtime::control_dir(&state.runtime.data_dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", dir.display()))?;
        restrict_dir_permissions(&dir)?;

        let socket_path = dir.join("control.sock");
        if socket_path.exists() {
            match UnixStream::connect(&socket_path).await {
                Ok(_) => anyhow::bail!(
                    "another McpMux daemon is already listening on {}",
                    socket_path.display()
                ),
                Err(_) => {
                    // Stale socket left by a crashed process.
                    let _ = std::fs::remove_file(&socket_path);
                }
            }
        }

        let listener = UnixListener::bind(&socket_path)
            .map_err(|e| anyhow::anyhow!("cannot bind {}: {e}", socket_path.display()))?;
        restrict_socket_permissions(&socket_path)?;

        info!(path = %socket_path.display(), "[control] listening");

        let task = tokio::spawn(accept_loop(listener, state));
        Ok(Self { socket_path, task })
    }

    #[cfg(windows)]
    pub async fn spawn(state: Arc<ControlState>) -> anyhow::Result<Self> {
        use std::os::windows::io::AsRawHandle;

        let pipe_path = mcpmux_runtime::control_socket_path(&state.runtime.data_dir);
        let pipe_name = pipe_path.to_str().ok_or_else(|| {
            anyhow::anyhow!(
                "control pipe path is not valid utf-8: {}",
                pipe_path.display()
            )
        })?;

        let first = match create_owner_only_pipe(pipe_name, true) {
            Ok(server) => server,
            Err(err) => {
                // Distinguish another live daemon run by this user from a pipe
                // squatted by another local user.
                if let Ok(probe) = ClientOptions::new().open(pipe_name) {
                    if mcpmux_control::windows_pipe::verify_handle_owner(probe.as_raw_handle())
                        .is_err()
                    {
                        anyhow::bail!(
                            "control pipe {} is held by another user; refusing to connect",
                            pipe_path.display()
                        );
                    }
                    anyhow::bail!(
                        "another McpMux daemon is already listening on {}",
                        pipe_path.display()
                    );
                }
                return Err(anyhow::anyhow!(
                    "cannot create control pipe {}: {err}",
                    pipe_path.display()
                ));
            }
        };

        // Create the reserve instance synchronously before returning so a client
        // connecting right after readiness never races into ERROR_PIPE_BUSY.
        let reserve = create_owner_only_pipe(pipe_name, false).map_err(|err| {
            anyhow::anyhow!(
                "cannot create reserve control pipe {}: {err}",
                pipe_path.display()
            )
        })?;

        info!(path = %pipe_path.display(), "[control] listening");

        let task = tokio::spawn(accept_loop(first, reserve, pipe_name.to_string(), state));
        Ok(Self {
            socket_path: pipe_path,
            task,
        })
    }

    #[cfg(not(any(unix, windows)))]
    pub async fn spawn(_state: Arc<ControlState>) -> anyhow::Result<Self> {
        anyhow::bail!("the mcpmuxd control socket is currently supported only on Unix and Windows")
    }

    /// Path of the bound socket or pipe (useful for tests and status output).
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.task.abort();
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(unix)]
async fn accept_loop(listener: UnixListener, state: Arc<ControlState>) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(state, stream).await {
                        debug!(error = %e, "[control] connection closed");
                    }
                });
            }
            Err(e) => {
                warn!(error = %e, "[control] accept failed");
            }
        }
    }
}

#[cfg(windows)]
const MAX_CONCURRENT_PIPE_CONNECTIONS: usize = 64;

#[cfg(windows)]
async fn create_pipe_with_retry(pipe_name: &str) -> NamedPipeServer {
    let mut delay_ms = 50u64;
    loop {
        match create_owner_only_pipe(pipe_name, false) {
            Ok(next) => return next,
            Err(e) => {
                warn!(
                    error = %e,
                    retry_ms = delay_ms,
                    "[control] failed to create named pipe instance, retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                delay_ms = (delay_ms * 2).min(2_000);
            }
        }
    }
}

#[cfg(windows)]
async fn accept_loop(
    first: NamedPipeServer,
    reserve: NamedPipeServer,
    pipe_name: String,
    state: Arc<ControlState>,
) {
    // Keep one idle instance in reserve at all times so a client arriving right
    // after another never hits ERROR_PIPE_BUSY. Both `first` and `reserve` were
    // created synchronously in `spawn()` with the owner-only DACL.
    let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_PIPE_CONNECTIONS));
    let mut server = first;
    let mut reserve = reserve;

    loop {
        match server.connect().await {
            Ok(()) => {
                let connected_client = server;
                server = reserve;
                let state = state.clone();
                let permits = Arc::clone(&permits);
                // Always serve the already-connected client before replenishing.
                tokio::spawn(async move {
                    let Ok(_permit) = permits.acquire_owned().await else {
                        return;
                    };
                    if let Err(e) = handle_connection(state, connected_client).await {
                        debug!(error = %e, "[control] connection closed");
                    }
                });
                reserve = create_pipe_with_retry(&pipe_name).await;
            }
            Err(e) => {
                warn!(error = %e, "[control] accept failed");
                // Rotate `reserve` into `server` so any client already waiting on
                // `reserve` is served instead of hanging indefinitely.
                server = reserve;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                reserve = create_pipe_with_retry(&pipe_name).await;
            }
        }
    }
}

#[cfg(unix)]
async fn handle_connection(state: Arc<ControlState>, stream: UnixStream) -> anyhow::Result<()> {
    // Authenticate by peer UID: only the owning user may control the daemon.
    let peer = stream
        .peer_cred()
        .map_err(|e| anyhow::anyhow!("cannot read peer credentials: {e}"))?;
    let expected = current_uid();
    if peer.uid() != expected {
        warn!(
            peer_uid = peer.uid(),
            expected_uid = expected,
            "[control] rejecting connection from a different user"
        );
        return Ok(());
    }

    let (read_half, write_half) = stream.into_split();
    serve_control_stream(state, BufReader::new(read_half), write_half).await
}

#[cfg(windows)]
async fn handle_connection(
    state: Arc<ControlState>,
    stream: NamedPipeServer,
) -> anyhow::Result<()> {
    use std::os::windows::io::AsRawHandle;

    let Some(client_pid) =
        mcpmux_control::windows_pipe::get_named_pipe_client_pid(stream.as_raw_handle())
    else {
        warn!("[control] rejecting named pipe connection with unknown client pid");
        return Ok(());
    };
    if let Err(e) = mcpmux_control::windows_pipe::verify_process_owner(client_pid) {
        warn!(
            client_pid,
            error = %e,
            "[control] rejecting named pipe connection from a different user"
        );
        return Ok(());
    }
    debug!(client_pid, "[control] accepted named pipe connection");

    let (read_half, write_half) = tokio::io::split(stream);
    serve_control_stream(state, BufReader::new(read_half), write_half).await
}

async fn serve_control_stream<R, W>(
    state: Arc<ControlState>,
    mut reader: R,
    mut write_half: W,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    loop {
        let request: RequestEnvelope = match read_frame(&mut reader).await {
            Ok(request) => request,
            Err(mcpmux_control::FrameError::Closed) => return Ok(()),
            Err(e) => {
                let response = ResponseEnvelope::error("", codes::BAD_FRAME, e.to_string());
                let _ = write_frame(&mut write_half, &response).await;
                return Ok(());
            }
        };

        if request.version != PROTOCOL_VERSION {
            let response = ResponseEnvelope::error(
                request.request_id,
                codes::INCOMPATIBLE_VERSION,
                format!(
                    "protocol version {} is not supported (daemon speaks {})",
                    request.version, PROTOCOL_VERSION
                ),
            );
            let _ = write_frame(&mut write_half, &response).await;
            return Ok(());
        }

        if Method::parse(&request.method) == Some(Method::EventsSubscribe) {
            // Subscribe before acknowledging: the ack promises every event
            // after it, and a client may mutate the moment it reads the ack.
            // A receiver created afterwards would miss those events.
            let receiver = state.runtime.subscribe_events();
            let ack = ResponseEnvelope::ok(
                &request.request_id,
                &serde_json::json!({"subscribed": true}),
            );
            write_frame(&mut write_half, &ack).await?;
            stream_events(receiver, &mut write_half).await;
            return Ok(());
        }

        let response = match dispatch(&state, &request).await {
            Ok(data) => ResponseEnvelope::ok(&request.request_id, &data),
            Err(err) => ResponseEnvelope::error(&request.request_id, err.code, err.message),
        };

        if write_frame(&mut write_half, &response).await.is_err() {
            return Ok(());
        }
    }
}

async fn stream_events<W>(mut receiver: mcpmux_core::EventReceiver, writer: &mut W)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    while let Some(event) = receiver.recv().await {
        let envelope = EventEnvelope::new(event);
        if write_frame(writer, &envelope).await.is_err() {
            return;
        }
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: geteuid is always safe to call.
    unsafe { libc::geteuid() as u32 }
}

#[cfg(unix)]
fn restrict_dir_permissions(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| anyhow::anyhow!("cannot set permissions on {}: {e}", path.display()))
}

#[cfg(unix)]
fn restrict_socket_permissions(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| anyhow::anyhow!("cannot set permissions on {}: {e}", path.display()))
}
