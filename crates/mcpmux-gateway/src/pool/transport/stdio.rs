//! STDIO transport for MCP servers
//!
//! Handles connecting to MCP servers that run as child processes
//! communicating over stdin/stdout.
//!
//! Process stderr is captured via tokio's piped stderr and streamed to the
//! server log manager, making terminal output visible in the desktop log
//! viewer. This works generically for any runtime (npx, node, docker, python,
//! etc.). These logs are internal to the desktop app and are never exposed
//! externally via the HTTP gateway.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mcpmux_core::{LogLevel, LogSource, ServerLog, ServerLogManager};
#[cfg(not(any(unix, windows)))]
use rmcp::transport::ConfigureCommandExt;
use rmcp::transport::TokioChildProcess;
use rmcp::ServiceExt;
use tokio::process::{ChildStderr, Command};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

#[cfg(windows)]
use process_wrap::tokio::{CommandWrap, KillOnDrop};
#[cfg(unix)]
use process_wrap::tokio::{CommandWrap, KillOnDrop, ProcessGroup};

/// Longest stderr line kept from a stdio server; the rest of the line is
/// dropped. Without a cap a server writing without newlines grows memory
/// without bound.
const MAX_STDERR_LINE: usize = super::MAX_SERVER_LOG_LINE;

/// Number of recent stderr lines attached to a failed STDIO handshake.
const HANDSHAKE_STDERR_MAX_LINES: usize = 5;
/// Maximum characters kept per stderr line in a handshake error.
const HANDSHAKE_STDERR_LINE_CHARS: usize = 300;
/// Maximum characters kept for the complete stderr excerpt in a handshake error.
const HANDSHAKE_STDERR_TOTAL_CHARS: usize = 1_200;

/// Recent stderr lines of the current connection attempt, shared between the
/// stderr reader task and the handshake error path.
type StderrTail = Arc<Mutex<VecDeque<String>>>;

/// Kills a stdio server's whole process group when its child handle is
/// dropped.
///
/// The server runs as the leader of its own process group, and
/// [`ProcessGroup`] makes rmcp's kill reach the whole group. But after a
/// graceful shutdown (stdin closed, leader exited on its own) nothing kills
/// processes the server started, e.g. `node` under `npx`, so they would
/// outlive `servers disable` / `remove`. This guard sends `SIGKILL` to the
/// group once the handle goes away, whichever way the server stopped.
#[cfg(unix)]
mod group_kill {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::process::ExitStatus;

    use process_wrap::tokio::{ChildWrapper, CommandWrap, CommandWrapper};

    /// Process groups of stdio servers that are still running, so a quitting
    /// app can kill them even when destructors don't run.
    static LIVE_GROUPS: std::sync::Mutex<std::collections::BTreeSet<i32>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());

    fn live_groups() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<i32>> {
        LIVE_GROUPS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// SIGKILL every stdio server's process group still running.
    pub fn kill_all() {
        for pgid in std::mem::take(&mut *live_groups()) {
            // SAFETY: plain signal delivery to groups our servers lead.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }

    #[derive(Debug)]
    pub struct KillGroupOnDrop;

    /// SIGKILLs process group `0` on drop. A group with no processes left
    /// is a no-op (`ESRCH`).
    #[derive(Debug)]
    struct GroupGuard(Option<i32>);

    impl Drop for GroupGuard {
        fn drop(&mut self) {
            if let Some(pgid) = self.0.filter(|pgid| *pgid > 1) {
                live_groups().remove(&pgid);
                // SAFETY: plain signal delivery; the group is the one the
                // server leads (set up by `ProcessGroup::leader`).
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
        }
    }

    #[derive(Debug)]
    struct GroupChild {
        inner: Box<dyn ChildWrapper>,
        guard: GroupGuard,
    }

    impl ChildWrapper for GroupChild {
        fn inner(&self) -> &dyn ChildWrapper {
            self.inner.as_ref()
        }

        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self.inner.as_mut()
        }

        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            // Handing the child over must not kill it.
            let mut this = *self;
            if let Some(pgid) = this.guard.0.take() {
                live_groups().remove(&pgid);
            }
            this.inner.into_inner()
        }

        // Go through the process-group wrapper below, not straight to the
        // innermost child, so kills and waits cover the whole group.
        fn start_kill(&mut self) -> io::Result<()> {
            self.inner.start_kill()
        }

        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.inner.try_wait()
        }

        fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
            self.inner.wait()
        }

        fn signal(&self, sig: i32) -> io::Result<()> {
            self.inner.signal(sig)
        }
    }

    impl CommandWrapper for KillGroupOnDrop {
        fn wrap_child(
            &mut self,
            inner: Box<dyn ChildWrapper>,
            _core: &CommandWrap,
        ) -> io::Result<Box<dyn ChildWrapper>> {
            // The leader's pid is the group id.
            let pgid = inner.id().and_then(|id| i32::try_from(id).ok());
            if let Some(pgid) = pgid.filter(|pgid| *pgid > 1) {
                live_groups().insert(pgid);
            }
            Ok(Box::new(GroupChild {
                inner,
                guard: GroupGuard(pgid),
            }))
        }
    }
}

/// SIGKILL the process group of every stdio server still running. For app
/// exit, where the pool's graceful close may not finish and destructors may
/// not run. No-op on Windows, where the job object ends the tree.
pub fn kill_all_stdio_groups() {
    #[cfg(unix)]
    group_kill::kill_all();
}

use super::shell_env;
use super::TransportType;
use super::{create_client_handler, Transport, TransportConnectResult};

/// Apply platform-specific flags to a child process command.
///
/// - **Windows**: Sets `CREATE_NO_WINDOW` (`0x08000000`) so the child process does not
///   allocate a visible console window. Required because release builds use
///   `windows_subsystem = "windows"` (GUI subsystem) and Windows would otherwise create
///   a new console for every spawned console-subsystem child.
///
/// - **Unix (macOS / Linux)**: Calls `process_group(0)` to place the child in its own
///   process group, preventing terminal signals (`SIGINT`, `SIGTSTP`) sent to the parent
///   from propagating to MCP server child processes.
pub fn configure_child_process_platform(cmd: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
}

/// Windows job-object containment for a spawned stdio server.
///
/// `process-wrap`'s built-in [`JobObject`] wrapper must create the child
/// *suspended* so it can attach before the child spawns descendants, and then
/// resume it. On Windows that resume allocates the child's console **with a
/// visible window**, which defeats `CREATE_NO_WINDOW` — every stdio MCP server
/// ends up popping open a terminal window. Measured on Windows 11 with
/// Windows Terminal installed as the default console host: with `JobObject`
/// every child produced one visible terminal window, without it none did.
///
/// This wrapper attaches the job *after* the child is created and running, so
/// the console stays suppressed while the whole process tree is still
/// terminated when the child is dropped.
#[cfg(windows)]
mod job_tree {
    use std::io;

    use process_wrap::tokio::{ChildWrapper, CommandWrap, CommandWrapper};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// Attaches the spawned child to a kill-on-close Job Object.
    #[derive(Debug)]
    pub struct JobTree;

    /// Owns the job handle: closing it terminates every process in the job.
    ///
    /// `HANDLE` is not `Send`, but moving one between threads is sound;
    /// process-wrap marks its equivalent newtype the same way.
    #[derive(Debug)]
    struct JobOwner(HANDLE);

    unsafe impl Send for JobOwner {}
    unsafe impl Sync for JobOwner {}

    impl JobOwner {
        fn new_kill_on_close() -> io::Result<Self> {
            // Owned from the moment it exists, so every early return below
            // (and in `wrap_child`) closes it instead of leaking it.
            let job = JobOwner(unsafe { CreateJobObjectW(None, None)? });

            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )?;
            }
            Ok(job)
        }
    }

    impl Drop for JobOwner {
        fn drop(&mut self) {
            // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE tears down the whole tree here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    #[derive(Debug)]
    struct JobTreeChild {
        inner: Box<dyn ChildWrapper>,
        job: JobOwner,
    }

    impl ChildWrapper for JobTreeChild {
        fn inner(&self) -> &dyn ChildWrapper {
            self.inner.as_ref()
        }

        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self.inner.as_mut()
        }

        fn process_handle(&self) -> Option<std::os::windows::io::BorrowedHandle<'_>> {
            self.inner.process_handle()
        }

        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            // Leave the job handle open: closing it would terminate the whole
            // tree and leave the returned Child useless. This mirrors
            // process-wrap's own JobObjectChild::into_inner.
            let this = *self;
            std::mem::forget(this.job);
            this.inner.into_inner()
        }

        /// Terminate the whole tree, not just the root process, mirroring
        /// process-wrap's own `JobObjectChild::start_kill`.
        fn start_kill(&mut self) -> io::Result<()> {
            unsafe { TerminateJobObject(self.job.0, 1) }.map_err(io::Error::other)
        }
    }

    impl CommandWrapper for JobTree {
        /// Attach the already-running child to the job.
        ///
        /// Note the trade-off: between `CreateProcess` and this call the child
        /// is briefly running outside any job, so a fast wrapper (`cmd`, `npx`)
        /// could in principle create a descendant that never joins the job and
        /// would survive when the handle closes. Attaching before execution
        /// requires `CREATE_SUSPENDED`, which is exactly what brings the
        /// terminal window back, so this window is accepted deliberately. In
        /// practice the window is sub-millisecond and the wrappers that would
        /// exploit it need tens of milliseconds to start their own child.
        fn wrap_child(
            &mut self,
            inner: Box<dyn ChildWrapper>,
            _core: &CommandWrap,
        ) -> io::Result<Box<dyn ChildWrapper>> {
            let job = JobOwner::new_kill_on_close()?;

            let process = inner
                .try_inner_child()
                .and_then(|child| child.raw_handle())
                .ok_or_else(|| io::Error::other("spawned child has no process handle"))?;

            unsafe { AssignProcessToJobObject(job.0, HANDLE(process)) }
                .map_err(|e| io::Error::other(format!("AssignProcessToJobObject failed: {e}")))?;

            Ok(Box::new(JobTreeChild { inner, job }))
        }
    }
}

/// Build the stdio child command with the platform's required containment.
///
/// Windows job objects make the launched command and every descendant one
/// lifecycle unit. Dropping the RMCP transport therefore terminates wrapper
/// chains such as `npx -> cmd -> node`, rather than only the direct child.
#[cfg(windows)]
fn stdio_child_command(
    command_path: &std::path::Path,
    args: &[String],
    env: &HashMap<String, String>,
) -> CommandWrap {
    let mut command = CommandWrap::with_new(command_path, |cmd| {
        cmd.args(args).envs(env);
        // Sets CREATE_NO_WINDOW. It must stay the *only* console-related flag:
        // adding CREATE_SUSPENDED (as process-wrap's JobObject does) brings
        // the terminal window back, which is why `job_tree` exists.
        configure_child_process_platform(cmd);
    });
    command.wrap(KillOnDrop);
    command.wrap(job_tree::JobTree);
    command
}

/// The command for a stdio server on Unix: its own process group, killed as
/// a whole (see [`group_kill`]).
#[cfg(unix)]
fn stdio_child_command(
    command_path: &std::path::Path,
    args: &[String],
    env: &HashMap<String, String>,
) -> CommandWrap {
    let mut command = CommandWrap::with_new(command_path, |cmd| {
        cmd.args(args).envs(env);
        configure_child_process_platform(cmd);
    });
    command.wrap(ProcessGroup::leader());
    command.wrap(KillOnDrop);
    command.wrap(group_kill::KillGroupOnDrop);
    command
}

/// Returns a helpful hint for common runtime-dependent commands when they fail.
fn command_hint(command: &str) -> &'static str {
    let cmd = command.rsplit(['/', '\\']).next().unwrap_or(command);
    if cmd == "docker" || cmd == "docker.exe" || cmd.starts_with("docker-") {
        " Ensure Docker Desktop is installed and running."
    } else {
        ""
    }
}

/// Spawn an async task that reads lines from the child process stderr, keeps
/// the most recent ones for handshake diagnostics, and logs them to the server
/// log manager.
///
/// The task runs until the stderr stream is closed (child process exits)
/// or an I/O error occurs.
fn spawn_stderr_reader(
    stderr: ChildStderr,
    log_manager: Option<Arc<ServerLogManager>>,
    space_id: Uuid,
    server_id: String,
    redact: Arc<Vec<String>>,
    stderr_tail: StderrTail,
) -> tokio::task::JoinHandle<()> {
    let space_id_str = space_id.to_string();
    let redact = Arc::new(redaction_needles(&redact));

    tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(stderr);
        loop {
            let message = match read_capped_line(&mut reader, MAX_STDERR_LINE).await {
                Ok(StderrLine::Line(line)) if line.is_empty() => continue,
                Ok(StderrLine::Line(line)) => line,
                Ok(StderrLine::TooLong) => {
                    if let Some(log_manager) = &log_manager {
                        let log = ServerLog::new(
                            LogLevel::Warn,
                            LogSource::Stderr,
                            format!("[stderr line longer than {MAX_STDERR_LINE} bytes dropped]"),
                        );
                        let _ = log_manager.append(&space_id_str, &server_id, log).await;
                    }
                    continue;
                }
                Ok(StderrLine::Eof) => {
                    // EOF - child process closed stderr
                    debug!(server_id = %server_id, "Stderr reader finished (stream closed)");
                    break;
                }
                Err(e) => {
                    debug!(
                        server_id = %server_id,
                        error = %e,
                        "Stderr reader stopped"
                    );
                    break;
                }
            };
            let message = super::scrub_secrets(&message, &redact);
            push_stderr_tail(&stderr_tail, &message);
            if let Some(log_manager) = &log_manager {
                let level = classify_stderr_line(&message);
                let log = ServerLog::new(level, LogSource::Stderr, &message);
                let _ = log_manager.append(&space_id_str, &server_id, log).await;
            }
        }
    })
}

/// Expand multiline secrets into per-line fragments so a PEM key or a
/// multi-line token printed line by line is still fully redacted. Sorting
/// longest first lets `scrub_secrets` replace a full secret before a fragment.
fn redaction_needles(secrets: &[String]) -> Vec<String> {
    let mut needles: Vec<String> = secrets
        .iter()
        .filter(|secret| !secret.is_empty())
        .cloned()
        .collect();

    for secret in secrets {
        if secret.contains('\n') || secret.contains('\r') {
            for line in secret.lines() {
                let fragment = line.trim();
                if fragment.chars().count() >= 8 {
                    needles.push(fragment.to_string());
                }
            }
        }
    }

    needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
    needles.dedup();
    needles
}

/// Keep the last few non-empty stderr lines, each truncated to a bounded size.
fn push_stderr_tail(tail: &StderrTail, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }

    let line = truncate_from_start(line, HANDSHAKE_STDERR_LINE_CHARS);
    let mut queue = tail.lock().unwrap_or_else(|e| e.into_inner());
    queue.push_back(line);
    while queue.len() > HANDSHAKE_STDERR_MAX_LINES {
        queue.pop_front();
    }
}

/// Return the tail (most recent part) of a long line, marking the cut.
fn truncate_from_start(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }

    let tail: String = text.chars().skip(count - max_chars).collect();
    format!("…{tail}")
}

fn stderr_tail_snapshot(tail: &StderrTail) -> Vec<String> {
    tail.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect()
}

/// Append a bounded, already-redacted stderr excerpt to an error message.
fn append_stderr_context(message: String, stderr_lines: &[String]) -> String {
    if stderr_lines.is_empty() {
        return message;
    }

    let mut excerpt = stderr_lines.join(" | ");
    if excerpt.chars().count() > HANDSHAKE_STDERR_TOTAL_CHARS {
        excerpt = truncate_from_start(&excerpt, HANDSHAKE_STDERR_TOTAL_CHARS);
    }

    format!("{message} Server stderr: {excerpt}")
}

/// Wait (bounded) for the stderr reader to drain what the child wrote before
/// exiting, so the handshake failure can explain the real cause instead of
/// stopping at an informational line printed earlier.
async fn collect_handshake_stderr(
    tail: &StderrTail,
    reader: Option<tokio::task::JoinHandle<()>>,
) -> Vec<String> {
    if let Some(mut handle) = reader {
        if tokio::time::timeout(Duration::from_millis(500), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
    }

    stderr_tail_snapshot(tail)
}

/// One read from a server's stderr.
#[derive(Debug, PartialEq, Eq)]
enum StderrLine {
    Line(String),
    /// A line longer than the cap; its contents were skipped.
    TooLong,
    Eof,
}

/// Read the next line, holding at most `max` bytes of it. The rest of an
/// over-long line is read and thrown away so the stream stays in sync and
/// the pipe keeps draining (a reader that stopped would leave the server
/// blocked on, or killed by, its next write).
async fn read_capped_line<R>(reader: &mut R, max: usize) -> std::io::Result<StderrLine>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    // Room for `max` bytes of text plus a `\r\n` terminator.
    let mut buf = Vec::new();
    let n = (&mut *reader)
        .take(max as u64 + 2)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(StderrLine::Eof);
    }
    let ended = buf.ends_with(b"\n");
    if ended {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    if buf.len() > max {
        if !ended {
            let mut scratch = Vec::new();
            loop {
                scratch.clear();
                let n = (&mut *reader)
                    .take(64 * 1024)
                    .read_until(b'\n', &mut scratch)
                    .await?;
                if n == 0 || scratch.ends_with(b"\n") {
                    break;
                }
            }
        }
        return Ok(StderrLine::TooLong);
    }
    Ok(StderrLine::Line(String::from_utf8_lossy(&buf).into_owned()))
}

/// Classify a stderr line into a log level based on content heuristics.
fn classify_stderr_line(line: &str) -> LogLevel {
    let lower = line.to_lowercase();
    if lower.contains("error") || lower.contains("panic") || lower.contains("fatal") {
        LogLevel::Error
    } else if lower.contains("warn") {
        LogLevel::Warn
    } else if lower.contains("debug") || lower.contains("trace") {
        LogLevel::Debug
    } else {
        LogLevel::Info
    }
}

/// STDIO transport for child process MCP servers
pub struct StdioTransport {
    command: String,
    args: Vec<String>,
    env: HashMap<String, String>,
    space_id: Uuid,
    server_id: String,
    log_manager: Option<Arc<ServerLogManager>>,
    connect_timeout: Duration,
    event_tx: Option<tokio::sync::broadcast::Sender<mcpmux_core::DomainEvent>>,
    /// Secret values scrubbed from stderr before it is logged.
    redact: Arc<Vec<String>>,
}

impl StdioTransport {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        space_id: Uuid,
        server_id: String,
        log_manager: Option<Arc<ServerLogManager>>,
        connect_timeout: Duration,
        event_tx: Option<tokio::sync::broadcast::Sender<mcpmux_core::DomainEvent>>,
    ) -> Self {
        Self {
            command,
            args,
            env,
            space_id,
            server_id,
            log_manager,
            connect_timeout,
            event_tx,
            redact: Arc::new(Vec::new()),
        }
    }

    /// Scrub these exact values (the server's own secrets) from its stderr
    /// before writing it to the server log.
    pub fn with_redacted_values(mut self, values: Vec<String>) -> Self {
        self.redact = Arc::new(values);
        self
    }

    /// Log a message to the server log manager.
    async fn log(&self, level: LogLevel, source: LogSource, message: String) {
        if let Some(log_manager) = &self.log_manager {
            let log = ServerLog::new(level, source, message);
            if let Err(e) = log_manager
                .append(&self.space_id.to_string(), &self.server_id, log)
                .await
            {
                error!("Failed to write log: {}", e);
            }
        }
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn connect(&self) -> TransportConnectResult {
        info!(
            server_id = %self.server_id,
            command = %self.command,
            "Connecting to STDIO server"
        );

        // Log connection attempt. Do NOT log resolved args — `${input:...}`
        // placeholders are already substituted by this point, so secret
        // inputs passed as CLI args (a common MCP server pattern, e.g.
        // `--api-key sk-...`) would land in plaintext `current.log` and
        // defeat the encrypted-credentials guarantee. Log the command and an
        // arg count only.
        self.log(
            LogLevel::Info,
            LogSource::Connection,
            format!(
                "Connecting to server: {} ({} arg(s))",
                self.command,
                self.args.len()
            ),
        )
        .await;

        // Resolve the user's full shell PATH (cached after first call).
        // On macOS/Linux, GUI apps have a minimal PATH that doesn't include
        // Homebrew, nvm, Volta, fnm, or /usr/local/bin — this fixes that.
        let shell_path = shell_env::get_shell_path();

        // Validate command exists, using the shell-resolved PATH when available
        let command_path = match resolve_command(&self.command, shell_path) {
            Ok(path) => path,
            Err(_) => {
                let hint = command_hint(&self.command);
                let err = format!(
                    "Command not found: {}. Ensure it's installed and in PATH.{hint}",
                    self.command
                );
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::Connection, err.clone())
                    .await;
                return TransportConnectResult::Failed(err);
            }
        };

        debug!(
            server_id = %self.server_id,
            path = ?command_path,
            "Found command"
        );

        // Build the child process environment:
        // - Start with user-configured env vars (from resolution.rs)
        // - Inject the shell-resolved PATH so child processes can find
        //   their own dependencies (e.g., npx needs to find node)
        let args = self.args.clone();
        let mut env = self.env.clone();
        inject_shell_path(&mut env, shell_path);

        #[cfg(windows)]
        let child = TokioChildProcess::builder(stdio_child_command(&command_path, &args, &env))
            .stderr(Stdio::piped())
            .spawn();

        #[cfg(unix)]
        let child = TokioChildProcess::builder(stdio_child_command(&command_path, &args, &env))
            .stderr(Stdio::piped())
            .spawn();

        #[cfg(not(any(unix, windows)))]
        let child = TokioChildProcess::builder(Command::new(&command_path).configure(move |cmd| {
            cmd.args(&args).envs(&env).kill_on_drop(true);
            configure_child_process_platform(cmd);
        }))
        .stderr(Stdio::piped())
        .spawn();

        let (transport, child_stderr) = match child {
            Ok(result) => result,
            Err(e) => {
                let hint = command_hint(&self.command);
                let err = format!("Failed to spawn process: {e}.{hint}");
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::Connection, err.clone())
                    .await;
                return TransportConnectResult::Failed(err);
            }
        };

        // Start the async stderr reader if we got a handle. It runs even without
        // a log manager because the recent lines feed handshake diagnostics.
        let stderr_tail: StderrTail = Arc::new(Mutex::new(VecDeque::new()));
        let mut stderr_reader: Option<tokio::task::JoinHandle<()>> = None;
        if let Some(stderr) = child_stderr {
            stderr_reader = Some(spawn_stderr_reader(
                stderr,
                self.log_manager.clone(),
                self.space_id,
                self.server_id.clone(),
                Arc::clone(&self.redact),
                Arc::clone(&stderr_tail),
            ));
        } else {
            warn!(
                server_id = %self.server_id,
                "No stderr handle available - process logs will not be captured"
            );
        }

        // Create client handler
        let client_handler = create_client_handler(
            &self.server_id,
            self.space_id,
            self.event_tx.clone(),
            self.log_manager.clone(),
            Arc::clone(&self.redact),
        );

        // Connect with timeout
        let connect_future = client_handler.serve(transport);
        let client = match tokio::time::timeout(self.connect_timeout, connect_future).await {
            Ok(Ok(client)) => client,
            Ok(Err(e)) => {
                let hint = command_hint(&self.command);
                let stderr_lines =
                    collect_handshake_stderr(&stderr_tail, stderr_reader.take()).await;
                let err = append_stderr_context(
                    format!("MCP handshake failed: {e}.{hint}"),
                    &stderr_lines,
                );
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::Connection, err.clone())
                    .await;
                return TransportConnectResult::Failed(err);
            }
            Err(_) => {
                let hint = command_hint(&self.command);
                let stderr_lines =
                    collect_handshake_stderr(&stderr_tail, stderr_reader.take()).await;
                let err = append_stderr_context(
                    format!("Connection timeout ({:?}).{hint}", self.connect_timeout),
                    &stderr_lines,
                );
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::Connection, err.clone())
                    .await;
                return TransportConnectResult::Failed(err);
            }
        };

        info!(
            server_id = %self.server_id,
            "STDIO server connected"
        );

        self.log(
            LogLevel::Info,
            LogSource::Connection,
            "Server connected successfully".to_string(),
        )
        .await;

        TransportConnectResult::Connected(client)
    }

    fn transport_type(&self) -> TransportType {
        TransportType::Stdio
    }

    fn description(&self) -> String {
        format!("stdio:{}", self.command)
    }
}

/// Resolve a command binary using the shell-resolved PATH when available.
///
/// Falls back to the standard `which::which()` (which uses the process PATH)
/// if no shell PATH was resolved.
fn resolve_command(
    command: &str,
    shell_path: Option<&std::ffi::OsString>,
) -> Result<std::path::PathBuf, which::Error> {
    if let Some(path) = shell_path {
        which::which_in(command, Some(path), ".")
            .or_else(|_| which::which_in(format!("{}.exe", command), Some(path), "."))
    } else {
        which::which(command).or_else(|_| which::which(format!("{}.exe", command)))
    }
}

/// Inject the shell-resolved PATH into the child process environment.
///
/// This ensures child processes (e.g., npx spawning node) can find their
/// own dependencies even when the parent GUI app has a minimal PATH.
///
/// Only injects if the user hasn't explicitly set PATH in their env overrides.
fn inject_shell_path(env: &mut HashMap<String, String>, shell_path: Option<&std::ffi::OsString>) {
    if env.contains_key("PATH") {
        return; // User explicitly set PATH — respect it
    }

    if let Some(path) = shell_path {
        if let Some(path_str) = path.to_str() {
            env.insert("PATH".to_string(), path_str.to_string());
        }
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn a_line_of_exactly_the_cap_is_kept_whatever_its_line_ending() {
        let input = format!(
            "{}\r\n{}\n{}",
            "a".repeat(10),
            "b".repeat(10),
            "c".repeat(11)
        );
        let mut reader = tokio::io::BufReader::new(input.as_bytes());
        let mut got = Vec::new();
        loop {
            match read_capped_line(&mut reader, 10).await.unwrap() {
                StderrLine::Eof => break,
                other => got.push(other),
            }
        }
        assert_eq!(
            got,
            vec![
                StderrLine::Line("a".repeat(10)),
                StderrLine::Line("b".repeat(10)),
                StderrLine::TooLong,
            ]
        );
    }

    #[tokio::test]
    async fn stderr_lines_are_capped_and_the_stream_continues() {
        let input = format!("short\n{}\nnext\r\nlast", "x".repeat(50));
        let mut reader = tokio::io::BufReader::new(input.as_bytes());
        let mut got = Vec::new();
        loop {
            match read_capped_line(&mut reader, 10).await.unwrap() {
                StderrLine::Eof => break,
                other => got.push(other),
            }
        }
        assert_eq!(
            got,
            vec![
                StderrLine::Line("short".into()),
                StderrLine::TooLong,
                StderrLine::Line("next".into()),
                StderrLine::Line("last".into()),
            ]
        );
    }

    #[test]
    fn stderr_lines_have_the_servers_secrets_scrubbed() {
        let secrets = vec![
            "ghp_longer_secret_value".to_string(),
            "sk-12345678".to_string(),
        ];
        assert_eq!(
            crate::pool::transport::scrub_secrets(
                "auth failed for ghp_longer_secret_value (sk-12345678)",
                &secrets
            ),
            "auth failed for [redacted] ([redacted])"
        );
        assert_eq!(
            crate::pool::transport::scrub_secrets("nothing to hide", &secrets),
            "nothing to hide"
        );
    }

    #[test]
    fn multiline_secret_fragments_are_scrubbed() {
        let secret = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----".to_string();
        let needles = redaction_needles(&[secret]);

        let scrubbed = crate::pool::transport::scrub_secrets(
            "error loading MIIEvQIBADANBgkqhkiG9w0BAQEFAASC",
            &needles,
        );

        assert_eq!(scrubbed, "error loading [redacted]");
    }

    #[test]
    fn stderr_tail_keeps_only_recent_lines_and_bounds_their_size() {
        let tail: StderrTail = Arc::new(Mutex::new(VecDeque::new()));
        for i in 0..8 {
            push_stderr_tail(&tail, &format!("line {i}"));
        }
        push_stderr_tail(&tail, "   ");
        push_stderr_tail(&tail, &format!("{}END", "x".repeat(1_000)));

        let lines = stderr_tail_snapshot(&tail);
        assert_eq!(lines.len(), HANDSHAKE_STDERR_MAX_LINES);
        assert_eq!(lines[0], "line 4");
        assert_eq!(lines[3], "line 7");
        assert!(lines[4].ends_with("END"));
        assert!(lines[4].chars().count() <= HANDSHAKE_STDERR_LINE_CHARS + 1);
        assert!(lines[4].starts_with('…'));
    }

    #[test]
    fn handshake_error_appends_stderr_only_when_present() {
        let plain = append_stderr_context("MCP handshake failed: bad.".into(), &[]);
        assert_eq!(plain, "MCP handshake failed: bad.");

        let with_stderr = append_stderr_context(
            "MCP handshake failed: bad.".into(),
            &[
                "LoginRefreshRequired".to_string(),
                "reauthenticate".to_string(),
            ],
        );
        assert_eq!(
            with_stderr,
            "MCP handshake failed: bad. Server stderr: LoginRefreshRequired | reauthenticate"
        );

        let long = append_stderr_context(
            "MCP handshake failed: bad.".into(),
            &[format!("{}TAIL", "a".repeat(5_000))],
        );
        assert!(long.contains("TAIL"));
        assert!(long.chars().count() < 1_500);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_handshake_failure_exposes_redacted_server_stderr() {
        let transport = StdioTransport::new(
            "sh".to_string(),
            vec![
                "-c".to_string(),
                "echo 'botocore.exceptions.LoginRefreshRequired: super-secret expired' >&2; exit 1"
                    .to_string(),
            ],
            HashMap::new(),
            Uuid::new_v4(),
            "aws-mcp".to_string(),
            None,
            Duration::from_secs(3),
            None,
        )
        .with_redacted_values(vec!["super-secret".to_string()]);

        let result = transport.connect().await;
        let TransportConnectResult::Failed(err) = result else {
            panic!("expected the handshake to fail");
        };

        assert!(err.contains("MCP handshake failed:"), "{err}");
        assert!(err.contains("Server stderr:"), "{err}");
        assert!(err.contains("LoginRefreshRequired"), "{err}");
        assert!(err.contains("[redacted]"), "{err}");
        assert!(!err.contains("super-secret"), "{err}");
    }

    #[tokio::test]
    async fn collect_handshake_stderr_waits_for_staggered_reader_lines() {
        let tail: StderrTail = Arc::new(Mutex::new(VecDeque::new()));
        let tail_for_task = Arc::clone(&tail);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            push_stderr_tail(&tail_for_task, "banner: starting");
            tokio::time::sleep(Duration::from_millis(80)).await;
            push_stderr_tail(&tail_for_task, "LoginRefreshRequired: late cause");
        });

        let lines = collect_handshake_stderr(&tail, Some(handle)).await;

        assert_eq!(
            lines,
            vec![
                "banner: starting".to_string(),
                "LoginRefreshRequired: late cause".to_string(),
            ]
        );
    }

    use super::*;
    use std::ffi::OsString;

    #[cfg(windows)]
    #[test]
    fn stdio_child_command_contains_windows_tree_containment() {
        let command = stdio_child_command(std::path::Path::new("cmd.exe"), &[], &HashMap::new());

        assert!(command.has_wrap::<KillOnDrop>());
        assert!(command.has_wrap::<job_tree::JobTree>());
    }

    // ── resolve_command tests ──────────────────────────────────────

    #[test]
    fn test_resolve_command_finds_sh_with_shell_path() {
        // /bin/sh exists on every Unix system
        #[cfg(unix)]
        {
            let path = OsString::from("/bin:/usr/bin");
            let result = resolve_command("sh", Some(&path));
            assert!(result.is_ok(), "Should find 'sh' in /bin:/usr/bin");
        }
    }

    #[test]
    fn test_resolve_command_finds_command_without_shell_path() {
        // Without shell_path, falls back to which::which (uses process PATH)
        #[cfg(unix)]
        {
            let result = resolve_command("sh", None);
            assert!(result.is_ok(), "Should find 'sh' via process PATH");
        }
    }

    #[test]
    fn test_resolve_command_returns_error_for_nonexistent() {
        let fake_path = OsString::from("/nonexistent/path");
        let result = resolve_command("this_command_surely_does_not_exist_xyz", Some(&fake_path));
        assert!(result.is_err(), "Should fail for nonexistent command");
    }

    #[test]
    fn test_resolve_command_not_found_in_restricted_path() {
        // Even if 'sh' exists, it shouldn't be found if PATH points elsewhere
        let path = OsString::from("/tmp/empty_dir_that_does_not_exist");
        let result = resolve_command("sh", Some(&path));
        assert!(
            result.is_err(),
            "Should not find 'sh' in a path that doesn't contain it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_command_with_full_shell_path() {
        // Use the actual shell-resolved PATH to find a real command
        if let Some(shell_path) = shell_env::get_shell_path() {
            let result = resolve_command("sh", Some(shell_path));
            assert!(result.is_ok(), "Should find 'sh' using resolved shell PATH");
        }
    }

    // ── inject_shell_path tests ────────────────────────────────────

    #[test]
    fn test_inject_shell_path_adds_when_missing() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());

        let path = OsString::from("/usr/bin:/usr/local/bin");
        inject_shell_path(&mut env, Some(&path));

        assert_eq!(
            env.get("PATH"),
            Some(&"/usr/bin:/usr/local/bin".to_string()),
            "PATH should be injected"
        );
        assert_eq!(
            env.get("FOO"),
            Some(&"bar".to_string()),
            "Existing vars should be preserved"
        );
    }

    #[test]
    fn test_inject_shell_path_respects_existing_path() {
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), "/custom/path".to_string());

        let path = OsString::from("/usr/bin:/usr/local/bin");
        inject_shell_path(&mut env, Some(&path));

        assert_eq!(
            env.get("PATH"),
            Some(&"/custom/path".to_string()),
            "User-set PATH should not be overridden"
        );
    }

    #[test]
    fn test_inject_shell_path_noop_when_none() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());

        inject_shell_path(&mut env, None);

        assert!(
            !env.contains_key("PATH"),
            "Should not inject PATH when shell_path is None"
        );
    }

    #[test]
    fn test_inject_shell_path_empty_env() {
        let mut env = HashMap::new();

        let path = OsString::from("/a:/b:/c");
        inject_shell_path(&mut env, Some(&path));

        assert_eq!(env.get("PATH"), Some(&"/a:/b:/c".to_string()));
        assert_eq!(env.len(), 1, "Should only have PATH");
    }

    // ── command_hint tests ─────────────────────────────────────────

    #[test]
    fn test_command_hint_docker() {
        assert!(command_hint("docker").contains("Docker Desktop"));
        assert!(command_hint("/usr/local/bin/docker").contains("Docker Desktop"));
    }

    #[test]
    fn test_command_hint_non_docker() {
        assert_eq!(command_hint("npx"), "");
        assert_eq!(command_hint("node"), "");
        assert_eq!(command_hint("python"), "");
    }

    // ── classify_stderr_line tests ─────────────────────────────────

    #[test]
    fn test_classify_stderr_error() {
        assert_eq!(
            classify_stderr_line("ERROR: something failed"),
            LogLevel::Error
        );
        assert_eq!(
            classify_stderr_line("fatal: not a git repository"),
            LogLevel::Error
        );
        assert_eq!(
            classify_stderr_line("thread 'main' panicked"),
            LogLevel::Error
        );
    }

    #[test]
    fn test_classify_stderr_warn() {
        assert_eq!(
            classify_stderr_line("WARN: deprecated feature"),
            LogLevel::Warn
        );
        assert_eq!(
            classify_stderr_line("Warning: something is off"),
            LogLevel::Warn
        );
    }

    #[test]
    fn test_classify_stderr_debug() {
        assert_eq!(
            classify_stderr_line("DEBUG: internal state"),
            LogLevel::Debug
        );
        assert_eq!(
            classify_stderr_line("trace: verbose output"),
            LogLevel::Debug
        );
    }

    #[test]
    fn test_classify_stderr_info_default() {
        assert_eq!(
            classify_stderr_line("Server listening on port 3000"),
            LogLevel::Info
        );
    }
}
