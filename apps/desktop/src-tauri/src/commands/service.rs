//! Control of the McpMux daemon service from the desktop.
//!
//! In attached mode the MCP gateway lives inside `mcpmuxd`, so the Gateway
//! card's Stop/Start/Restart controls drive that process/service:
//!
//! * **macOS** — the launchd agent (`launchctl bootout/bootstrap/kickstart`),
//!   discovered from `MCPMUX_SERVICE_PLIST` or the conventional
//!   `~/Library/LaunchAgents/com.mcpmux.daemon.plist`.
//! * **Linux** — the `systemd --user` unit (`MCPMUX_SERVICE_UNIT` or
//!   `mcpmux.service`); if no unit exists, falls back to managing the
//!   `mcpmuxd` process directly.
//! * **Windows** — manages the `mcpmuxd.exe` process directly (spawn/kill),
//!   since Windows service support is not part of the daemon yet. A restart
//!   relaunches it with the command line it was started with.
//!
//! When nothing is discoverable, `configured` is false and the UI hides the
//! controls instead of offering a button that cannot work.
//!
//! Without a supervisor the daemon is managed by pid: the pid the daemon
//! reports in `status`, checked against the process actually serving the
//! control socket (as `mcpmux-cli daemon restart` does). A stop waits for that
//! process to exit, because the data-dir lock and the gateway port are only
//! released then; a replacement started earlier would find the lock taken and
//! exit. Other `mcpmuxd` processes (other data dirs, other users) are never
//! touched.
//!
//! Every command shells out (`launchctl`, `systemctl`, `taskkill`, ...) and
//! may wait for a process to exit, so the work runs on the blocking pool,
//! never on the UI thread or an async worker.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::AppState;

/// How long a stopped daemon may take to drain and exit.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);

/// What the UI needs to render the service controls.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    /// True when a service/process was found and can be controlled.
    pub configured: bool,
    /// True when the app is attached to a daemon (so the gateway is the daemon's).
    pub attached: bool,
    /// True when the daemon is currently running.
    pub running: bool,
    /// Human-readable target: launchd label, systemd unit, or process name.
    pub label: Option<String>,
    /// Path backing the service (plist, unit file, or daemon binary).
    pub plist_path: Option<String>,
}

/// The daemon serving this app's control socket, as far as it can be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonProcess {
    /// Nothing answers on the control socket.
    NotRunning,
    /// The daemon answers, and the pid it reports is the socket's peer.
    Verified(u32),
    /// The daemon answers, but the pid it reports cannot be confirmed: the OS
    /// gave no peer pid, or a different one (another pid namespace, such as
    /// a sandboxed app talking to a host daemon).
    Unverified(u32),
}

impl DaemonProcess {
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn is_running(self) -> bool {
        !matches!(self, Self::NotRunning)
    }

    /// The pid to stop, or `None` when nothing runs. Refuses to guess: a stop
    /// that silently did nothing would show a running daemon as stopped.
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn target(self) -> Result<Option<u32>, String> {
        match self {
            Self::NotRunning => Ok(None),
            Self::Verified(pid) => Ok(Some(pid)),
            Self::Unverified(pid) => Err(format!(
                "the McpMux daemon reports pid {pid}, but the process serving its control \
                 socket could not be confirmed, so it was not stopped. Stop mcpmuxd from \
                 the service manager that started it."
            )),
        }
    }
}

/// Report whether the daemon can be controlled and whether it runs.
pub(crate) async fn status(app_state: &AppState) -> ServiceStatus {
    let attached = app_state.is_attached();
    let data_dir = app_state.data_dir().to_path_buf();
    // A daemon that holds the socket but does not answer is running too.
    let (process, answering) = match daemon_process(app_state).await {
        Ok(process) => (process, process != DaemonProcess::NotRunning),
        Err(_) => (DaemonProcess::NotRunning, true),
    };
    let mut status = blocking(move || Ok(imp::status(attached, Some(&data_dir), process)))
        .await
        .unwrap_or(ServiceStatus {
            configured: false,
            attached,
            running: false,
            label: None,
            plist_path: None,
        });
    // A daemon that answers is running, whoever started it (the service
    // manager, the CLI, or a terminal).
    status.running |= answering;
    status
}

/// Start the daemon, unless one already answers for this data directory:
/// a second one would only find the lock taken and exit.
pub(crate) async fn start(app_state: &AppState) -> Result<(), String> {
    if daemon_process(app_state).await? != DaemonProcess::NotRunning {
        return Ok(());
    }
    let spawn_check = ensure_reachable_after_start(app_state);
    let data_dir = app_state.data_dir().to_path_buf();
    blocking(move || imp::start(Some(&data_dir), spawn_check)).await
}

/// Whether two control endpoints are the same. Windows pipe names are case
/// insensitive.
pub(crate) fn same_endpoint(a: &std::path::Path, b: &std::path::Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

/// Whether a daemon this app spawns itself would be reachable.
///
/// A daemon listens on the socket derived from its data directory (and
/// `XDG_RUNTIME_DIR`), and a spawned one inherits this app's environment.
/// When the app was attached to another socket, such a daemon would run,
/// hold the lock, and never answer it. A daemon brought back by systemd or
/// launchd has its own environment, so this applies only where the app
/// spawns `mcpmuxd` itself.
fn ensure_reachable_after_start(app_state: &AppState) -> Result<(), String> {
    let Some(client) = app_state.control_client() else {
        return Ok(());
    };
    let derived = mcpmux_control_client::resolve_socket_path(Some(app_state.data_dir()), None)
        .map_err(|e| e.to_string())?;
    if same_endpoint(&derived, client.socket_path()) {
        Ok(())
    } else {
        Err(format!(
            "this app is attached to {}, but a daemon it starts for {} would listen on {}. \
             Start mcpmuxd the way it was started before.",
            client.socket_path().display(),
            app_state.data_dir().display(),
            derived.display()
        ))
    }
}

/// Stop the daemon and, without a supervisor, wait for it to exit.
pub(crate) async fn stop(app_state: &AppState) -> Result<(), String> {
    let data_dir = app_state.data_dir().to_path_buf();
    let process = daemon_process(app_state).await?;
    blocking(move || imp::stop(Some(&data_dir), process)).await
}

/// Restart the daemon so it picks up settings such as the port.
pub(crate) async fn restart(app_state: &AppState) -> Result<(), String> {
    let spawn_check = ensure_reachable_after_start(app_state);
    let data_dir = app_state.data_dir().to_path_buf();
    let process = daemon_process(app_state).await?;
    blocking(move || imp::restart(Some(&data_dir), process, spawn_check)).await
}

/// Run blocking service work off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("service control task failed: {e}"))?
}

/// Find the daemon serving this app's control socket.
///
/// The pid the daemon reports must match the process the OS says serves the
/// socket before it is used, so a stale or spoofed answer can never steer a
/// signal at another process.
///
/// Nothing accepting the connection is `NotRunning`. A daemon that accepts
/// it but does not answer `status` in time (busy, or wedged) is an error:
/// read as stopped, Stop would report success while it runs on, and Start
/// would launch a second one.
async fn daemon_process(app_state: &AppState) -> Result<DaemonProcess, String> {
    let Some(client) = app_state.control_client() else {
        return Ok(DaemonProcess::NotRunning);
    };
    let socket: PathBuf = client.socket_path().to_path_buf();
    let unresponsive = |why: String| {
        format!(
            "the McpMux daemon on {} is not answering ({why}); try again in a moment",
            socket.display()
        )
    };
    let probe = async {
        let Ok(mut client) =
            mcpmux_control_client::ControlClient::connect(None, Some(&socket)).await
        else {
            return Ok(DaemonProcess::NotRunning);
        };
        let peer = client.peer_pid().and_then(|p| u32::try_from(p).ok());
        let status: mcpmux_control::DaemonStatus = client
            .call_typed(mcpmux_control::Method::Status, serde_json::json!({}))
            .await
            .map_err(|e| unresponsive(e.to_string()))?;
        Ok(if peer == Some(status.pid) {
            DaemonProcess::Verified(status.pid)
        } else {
            DaemonProcess::Unverified(status.pid)
        })
    };
    tokio::time::timeout(Duration::from_secs(3), probe)
        .await
        .unwrap_or_else(|_| Err(unresponsive("no answer within 3 s".to_string())))
}

// ---------------------------------------------------------------------------
// macOS: launchd agent
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod imp {
    use super::{DaemonProcess, ServiceStatus};
    use std::path::{Path, PathBuf};

    pub const DEFAULT_LABEL: &str = "com.mcpmux.daemon";

    fn plist_path() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os("MCPMUX_SERVICE_PLIST") {
            let path = PathBuf::from(raw);
            return path.exists().then_some(path);
        }
        let home = dirs::home_dir()?;
        let path = home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{DEFAULT_LABEL}.plist"));
        path.exists().then_some(path)
    }

    fn uid() -> u32 {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(501)
    }

    fn label_of(plist: &Path) -> String {
        if let Some(label) = std::env::var_os("MCPMUX_SERVICE_LABEL") {
            return label.to_string_lossy().into_owned();
        }
        std::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :Label", &plist.to_string_lossy()])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_LABEL.to_string())
    }

    fn launchctl(args: &[String]) -> Result<std::process::Output, String> {
        std::process::Command::new("launchctl")
            .args(args)
            .output()
            .map_err(|e| format!("failed to run launchctl: {e}"))
    }

    /// launchd's description of the job, if it is loaded.
    fn job(label: &str) -> Option<String> {
        launchctl(&["print".into(), format!("gui/{}/{label}", uid())])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    }

    /// Whether the agent is loaded. A loaded job need not be running: it
    /// may have exited, or launchd may be throttling its relaunch.
    fn is_loaded(label: &str) -> bool {
        job(label).is_some()
    }

    /// Whether the agent's process is running now.
    fn is_running(label: &str) -> bool {
        job(label).is_some_and(|out| super::job_is_running(&out))
    }

    /// Whether the launchd job is the daemon this app sees: its process runs
    /// and is the daemon that answers (by the pid it reports). A loaded job
    /// that exited while a hand-started daemon holds the data directory is
    /// not; nor is a running job when nothing answers, which serves another
    /// data directory or is hung.
    fn serves(label: &str, process: DaemonProcess) -> bool {
        let pid = match process {
            DaemonProcess::Verified(pid) | DaemonProcess::Unverified(pid) => pid,
            DaemonProcess::NotRunning => return false,
        };
        job(label)
            .is_some_and(|out| super::job_is_running(&out) && super::job_pid(&out) == Some(pid))
    }

    /// Why the agent is not this app's to start, when its program arguments
    /// name another `--data-dir`. One naming none is trusted.
    fn foreign_agent(plist: &Path, label: &str, data_dir: Option<&Path>) -> Option<String> {
        let data_dir = data_dir?;
        let out = std::process::Command::new("plutil")
            .args(["-extract", "ProgramArguments", "json", "-o", "-"])
            .arg(plist)
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let words: Vec<String> = serde_json::from_slice(&out.stdout).ok()?;
        let theirs = super::data_dir_arg(&words)?;
        (!super::same_dir(&theirs, data_dir)).then(|| {
            format!(
                "the launchd agent {label} runs mcpmuxd for {}, not for this app's data \
                 directory {}. Start mcpmuxd for this data directory where it is managed.",
                theirs.display(),
                data_dir.display()
            )
        })
    }

    fn bootout(label: &str) -> Result<(), String> {
        let out = launchctl(&["bootout".into(), format!("gui/{}/{label}", uid())])?;
        if out.status.success() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.contains("No such process") || err.contains("not find service") {
            Ok(())
        } else {
            Err(err)
        }
    }

    fn kickstart(label: &str, kill: bool) -> Result<(), String> {
        let mut args = vec!["kickstart".to_string()];
        if kill {
            args.push("-k".into());
        }
        args.push(format!("gui/{}/{label}", uid()));
        let out = launchctl(&args)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    /// The error for a daemon that answers but was not started by launchd:
    /// launchctl cannot stop it, and this app does not signal processes it
    /// did not start on macOS.
    fn not_launchd(process: DaemonProcess) -> Option<String> {
        match process {
            DaemonProcess::Verified(pid) | DaemonProcess::Unverified(pid) => Some(format!(
                "mcpmuxd (pid {pid}) was not started by its launchd agent, so it cannot be \
                 stopped from here. Stop it where it was started."
            )),
            DaemonProcess::NotRunning => None,
        }
    }

    pub fn status(
        attached: bool,
        _data_dir: Option<&Path>,
        process: DaemonProcess,
    ) -> ServiceStatus {
        let Some(plist) = plist_path() else {
            return ServiceStatus {
                configured: false,
                attached,
                running: false,
                label: None,
                plist_path: None,
            };
        };
        let label = label_of(&plist);
        ServiceStatus {
            configured: true,
            attached,
            // This app's daemon answering, not merely a running agent: the
            // agent may run another data directory's daemon.
            running: process.is_running(),
            label: Some(label),
            plist_path: Some(plist.to_string_lossy().into_owned()),
        }
    }

    pub fn start(data_dir: Option<&Path>, _spawn_check: Result<(), String>) -> Result<(), String> {
        let plist = plist_path().ok_or_else(|| {
            "no McpMux service was found (expected a launchd agent under ~/Library/LaunchAgents)"
                .to_string()
        })?;
        // Start runs only when this app's daemon does not answer. A running
        // job then serves something else (another data directory, or it is
        // hung): kickstarting it would do nothing for this app.
        let label = label_of(&plist);
        if is_running(&label) {
            return Err(format!(
                "the launchd agent {label} is running, but the McpMux daemon this app uses \
                 does not answer: the agent may serve another data directory. Start mcpmuxd \
                 for this data directory where it is managed."
            ));
        }
        if let Some(err) = foreign_agent(&plist, &label, data_dir) {
            return Err(err);
        }
        let out = launchctl(&[
            "bootstrap".into(),
            format!("gui/{}", uid()),
            plist.to_string_lossy().into_owned(),
        ])?;
        if out.status.success() {
            return Ok(());
        }
        // `Bootstrap failed: 5` is what an already-loaded agent returns, but
        // also a malformed plist or a missing program. Only the first can be
        // recovered: a loaded job whose process exited (or is throttled) is
        // started now.
        if is_loaded(&label) {
            kickstart(&label, false)
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    pub fn stop(data_dir: Option<&Path>, process: DaemonProcess) -> Result<(), String> {
        let Some(plist) = plist_path() else {
            return not_launchd(process).map_or(Ok(()), Err);
        };
        let label = label_of(&plist);
        if serves(&label, process) {
            return bootout(&label);
        }
        // Another daemon answers: launchd cannot stop it.
        if let Some(err) = not_launchd(process) {
            return Err(err);
        }
        // Nothing answers, so a running job is not this app's daemon.
        if is_running(&label) {
            return Err(format!(
                "the launchd agent {label} is running, but the McpMux daemon this app uses \
                 does not answer: the agent may serve another data directory, so it was left \
                 running. Stop it where it is managed."
            ));
        }
        // Unload this app's loaded job that exited, so launchd does not
        // bring it back after the user stopped it.
        if is_loaded(&label) && foreign_agent(&plist, &label, data_dir).is_none() {
            bootout(&label)?;
        }
        Ok(())
    }

    pub fn restart(
        data_dir: Option<&Path>,
        process: DaemonProcess,
        _spawn_check: Result<(), String>,
    ) -> Result<(), String> {
        let plist =
            plist_path().ok_or_else(|| "no McpMux service was found to restart".to_string())?;
        let label = label_of(&plist);
        if !serves(&label, process) {
            // Another daemon answers: restarting the job would start a copy
            // that exits on the held lock, and leave that daemon running.
            if let Some(err) = not_launchd(process) {
                return Err(err);
            }
            // Nothing answers: a restart is a start, with its checks.
            return start(data_dir, Ok(()));
        }
        // The job runs this app's daemon: -k kills and relaunches it.
        if kickstart(&label, true).is_ok() {
            return Ok(());
        }
        let _ = bootout(&label);
        start(data_dir, Ok(()))
    }
}

/// The `--data-dir` a daemon command line names, if any.
fn data_dir_arg(words: &[String]) -> Option<PathBuf> {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if word == "--data-dir" {
            return words.next().map(PathBuf::from);
        }
        if let Some(value) = word.strip_prefix("--data-dir=") {
            return Some(PathBuf::from(value));
        }
    }
    None
}

/// Whether two paths name one directory (symlinks resolved where they
/// exist).
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn same_dir(a: &Path, b: &Path) -> bool {
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    resolve(a) == resolve(b)
}

/// The words of a systemd command line (an `ExecStart=` value), unquoted as
/// systemd does: single or double quotes, C and `\xNN` escapes, and the
/// doubled `%%` and `$$` that `mcpmuxd install` writes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn systemd_words(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut words = Vec::new();
    let mut word: Vec<u8> = Vec::new();
    let mut in_word = false;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        match b {
            b' ' | b'\t' | b'\n' if quote.is_none() => {
                if in_word {
                    words.push(String::from_utf8_lossy(&word).into_owned());
                    word.clear();
                    in_word = false;
                }
            }
            b'"' | b'\'' if quote.is_none() => {
                quote = Some(b);
                in_word = true;
            }
            _ if quote == Some(b) => quote = None,
            b'\\' if i < bytes.len() => {
                in_word = true;
                let e = bytes[i];
                i += 1;
                match e {
                    b'x' if i + 2 <= bytes.len() => {
                        match std::str::from_utf8(&bytes[i..i + 2])
                            .ok()
                            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                        {
                            Some(v) => {
                                word.push(v);
                                i += 2;
                            }
                            None => word.push(b'x'),
                        }
                    }
                    b'n' => word.push(b'\n'),
                    b't' => word.push(b'\t'),
                    other => word.push(other),
                }
            }
            b'%' | b'$' if bytes.get(i) == Some(&b) => {
                in_word = true;
                word.push(b);
                i += 1;
            }
            _ => {
                in_word = true;
                word.push(b);
            }
        }
    }
    if in_word {
        words.push(String::from_utf8_lossy(&word).into_owned());
    }
    words
}

/// The pid in `launchctl print` output, when the job's process runs.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn job_pid(print_output: &str) -> Option<u32> {
    print_output.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "pid").then(|| value.trim().parse().ok())?
    })
}

/// Whether `launchctl print` output describes a job whose process is
/// running (`state = running`), not merely a loaded one.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn job_is_running(print_output: &str) -> bool {
    print_output
        .lines()
        .any(|line| line.trim().replace(' ', "") == "state=running")
}

// ---------------------------------------------------------------------------
// Linux: systemd --user, with a process fallback
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod imp {
    use super::{DaemonProcess, ServiceStatus};
    use std::path::{Path, PathBuf};

    const DEFAULT_UNIT: &str = "mcpmux.service";

    fn unit() -> String {
        std::env::var("MCPMUX_SERVICE_UNIT").unwrap_or_else(|_| DEFAULT_UNIT.to_string())
    }

    fn unit_file() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os("MCPMUX_SERVICE_UNIT_FILE") {
            let path = PathBuf::from(raw);
            return path.exists().then_some(path);
        }
        let home = dirs::home_dir()?;
        let path = home
            .join(".config")
            .join("systemd")
            .join("user")
            .join(unit());
        path.exists().then_some(path)
    }

    fn systemctl(args: &[&str]) -> Result<std::process::Output, String> {
        std::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
            .map_err(|e| format!("failed to run systemctl: {e}"))
    }

    fn unit_available() -> bool {
        if unit_file().is_some() {
            return true;
        }
        let name = unit();
        systemctl(&["cat", name.as_str()])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn unit_active() -> bool {
        let name = unit();
        systemctl(&["is-active", "--quiet", name.as_str()])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// The pid of the unit's main process, when it runs one.
    fn unit_main_pid() -> Option<u32> {
        let name = unit();
        systemctl(&["show", "-p", "MainPID", "--value", name.as_str()])
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .filter(|pid| *pid != 0)
    }

    /// Whether the unit's `ExecStart` is for `data_dir`: one naming another
    /// `--data-dir` is not; one naming none is trusted.
    fn unit_serves_dir(data_dir: Option<&Path>) -> bool {
        let Some(data_dir) = data_dir else {
            return true;
        };
        let name = unit();
        let Some(out) = systemctl(&["cat", name.as_str()])
            .ok()
            .filter(|o| o.status.success())
        else {
            return true;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        // The last non-empty ExecStart= wins (a drop-in may replace it).
        let theirs = text
            .lines()
            .rev()
            .filter_map(|line| line.trim().strip_prefix("ExecStart="))
            .find(|value| !value.trim().is_empty())
            .and_then(|value| super::data_dir_arg(&super::systemd_words(value)));
        theirs.is_none_or(|theirs| super::same_dir(&theirs, data_dir))
    }

    /// Whether the unit is the way to control the daemon: it exists, and
    /// either its main process is the daemon this app sees, or nothing
    /// answers and the unit is idle and for this data directory (so starting
    /// it is the way to start one). A daemon started by hand (or by the CLI)
    /// next to the unit, and a unit for another data directory, are not the
    /// unit's: they go by pid.
    fn use_unit(process: DaemonProcess, data_dir: Option<&Path>) -> bool {
        if !unit_available() {
            return false;
        }
        match process {
            DaemonProcess::NotRunning => !unit_active() && unit_serves_dir(data_dir),
            // Unverified: the pid the daemon reports, which systemd (in the
            // same pid namespace as the daemon) also sees.
            DaemonProcess::Verified(pid) | DaemonProcess::Unverified(pid) => {
                unit_active() && unit_main_pid() == Some(pid)
            }
        }
    }

    fn unit_command(verb: &str) -> Result<(), String> {
        let name = unit();
        let out = systemctl(&[verb, name.as_str()])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    /// The program and arguments `pid` was started with, so a restart keeps
    /// its flags (`--log-dir`, `--key-provider`, ...), as `mcpmux-cli daemon
    /// restart` does.
    /// How a running daemon was started: enough to start it again the same
    /// way.
    struct Launch {
        exe: PathBuf,
        args: Vec<String>,
        /// Its working directory: a relative `--data-dir ./mm` resolves
        /// against it, not against this app's.
        cwd: Option<PathBuf>,
        /// The variables the daemon reads, as it had them (`None`: unset).
        env: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    fn command_line(pid: u32) -> Option<Launch> {
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let exe = std::fs::read_link(proc.join("exe")).ok()?;
        // After an upgrade the running binary was replaced: the link reads
        // "<path> (deleted)", and the path now holds the new build.
        let exe = match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
            Some(path) => PathBuf::from(path),
            None => exe,
        };
        if !exe.exists() {
            return None;
        }
        let args = super::cmdline_args(&std::fs::read(proc.join("cmdline")).ok()?);
        let cwd = std::fs::read_link(proc.join("cwd")).ok();
        let env = std::fs::read(proc.join("environ"))
            .ok()
            .map(|raw| {
                use std::os::unix::ffi::OsStrExt;
                super::DAEMON_ENV
                    .iter()
                    .map(|name| {
                        let value = raw.split(|b| *b == 0).find_map(|entry| {
                            entry
                                .strip_prefix(name.as_bytes())
                                .and_then(|rest| rest.strip_prefix(b"="))
                                .map(|v| std::ffi::OsStr::from_bytes(v).to_os_string())
                        });
                        (*name, value)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Launch {
            exe,
            args,
            cwd,
            env,
        })
    }

    fn daemon_bin() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os("MCPMUX_DAEMON_BIN") {
            let path = PathBuf::from(raw);
            return path.exists().then_some(path);
        }
        let exe = std::env::current_exe().ok()?;
        let sibling = exe.parent()?.join("mcpmuxd");
        sibling.exists().then_some(sibling)
    }

    /// Whether `pid` is still running. A zombie (exited, not yet reaped)
    /// counts as gone: it holds no lock, socket or port.
    fn process_alive(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // Format: `<pid> (<comm>) <state> ...`; comm may contain spaces/parens.
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.trim_start().chars().next());
        !matches!(state, Some('Z') | Some('X') | None)
    }

    /// SIGTERM the daemon and wait for it to exit.
    fn terminate(pid: u32) -> Result<(), String> {
        // SAFETY: plain signal delivery to the pid the daemon reported, after
        // checking it is the process serving the control socket.
        if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            return Err(format!("cannot signal mcpmuxd (pid {pid}): {err}"));
        }
        let deadline = std::time::Instant::now() + super::EXIT_TIMEOUT;
        while process_alive(pid) {
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "mcpmuxd (pid {pid}) did not exit within {}s",
                    super::EXIT_TIMEOUT.as_secs()
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Ok(())
    }

    pub fn status(
        attached: bool,
        _data_dir: Option<&Path>,
        process: DaemonProcess,
    ) -> ServiceStatus {
        if unit_available() {
            let name = unit();
            return ServiceStatus {
                configured: true,
                attached,
                // This app's daemon answering, not merely an active unit:
                // the unit may run another data directory's daemon.
                running: process.is_running(),
                label: Some(name),
                plist_path: unit_file().map(|p| p.to_string_lossy().into_owned()),
            };
        }
        let Some(bin) = daemon_bin() else {
            // A running daemon can still be stopped by pid.
            return ServiceStatus {
                configured: process.is_running(),
                attached,
                running: process.is_running(),
                label: process
                    .is_running()
                    .then(|| "mcpmuxd (process)".to_string()),
                plist_path: None,
            };
        };
        ServiceStatus {
            configured: true,
            attached,
            // Without a unit, "running" means this data dir's daemon answers;
            // any other mcpmuxd (another data dir, another user) is not ours.
            running: process.is_running(),
            label: Some("mcpmuxd (process)".to_string()),
            plist_path: Some(bin.to_string_lossy().into_owned()),
        }
    }

    pub fn start(data_dir: Option<&Path>, spawn_check: Result<(), String>) -> Result<(), String> {
        // Only an idle unit for this data directory is a way to start this
        // app's daemon (nothing answers, or `start` would not be here). An
        // active one runs a daemon that does not answer on this app's
        // socket: it serves another data directory (or is hung), and
        // `systemctl start` would do nothing.
        if use_unit(DaemonProcess::NotRunning, data_dir) {
            return unit_command("start");
        }
        spawn_check?;
        spawn_daemon(data_dir)
    }

    pub fn stop(data_dir: Option<&Path>, process: DaemonProcess) -> Result<(), String> {
        if use_unit(process, data_dir) {
            return unit_command("stop");
        }
        // Process fallback: stop this data dir's daemon only. Not running is
        // fine.
        match process.target()? {
            Some(pid) => terminate(pid),
            None => Ok(()),
        }
    }

    pub fn restart(
        data_dir: Option<&Path>,
        process: DaemonProcess,
        spawn_check: Result<(), String>,
    ) -> Result<(), String> {
        if use_unit(process, data_dir) {
            return unit_command("restart");
        }
        // Relaunch the daemon the way it was started. The old one must have
        // exited and released the data-dir lock first, or the new one exits
        // at once.
        let original = match process.target()? {
            Some(pid) => Some(command_line(pid).ok_or_else(|| super::launch_unknown(pid))?),
            None => None,
        };
        // A relaunch with the old command line, environment and directory
        // listens where the old daemon did. Only a daemon this app starts
        // for its data directory may not: refuse that before stopping
        // anything.
        if original.is_none() {
            spawn_check?;
        }
        stop(None, process)?;
        match original {
            Some(launch) => spawn(&launch),
            None => spawn_daemon(data_dir),
        }
    }

    fn spawn_daemon(data_dir: Option<&Path>) -> Result<(), String> {
        let bin = daemon_bin().ok_or_else(|| {
            "cannot find the mcpmuxd binary (set MCPMUX_DAEMON_BIN or install it next to the app)"
                .to_string()
        })?;
        let dir = data_dir
            .ok_or_else(|| "the daemon data directory is unknown".to_string())?
            .to_string_lossy()
            .into_owned();
        spawn(&Launch {
            exe: bin,
            args: vec!["--data-dir".to_string(), dir],
            cwd: None,
            env: Vec::new(),
        })
    }

    fn spawn(launch: &Launch) -> Result<(), String> {
        // `setsid -f` detaches the daemon from this process/terminal.
        let mut command = std::process::Command::new("setsid");
        command.arg("-f").arg(&launch.exe).args(&launch.args);
        if let Some(cwd) = launch.cwd.as_deref().filter(|d| d.is_dir()) {
            command.current_dir(cwd);
        }
        for (name, value) in &launch.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        // The daemon logs to its own files: it must not keep this app's
        // terminal or output pipe open for as long as it runs.
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| {
                if s.success() {
                    Ok(())
                } else {
                    Err("failed to start mcpmuxd".to_string())
                }
            })
            .map_err(|e| format!("failed to start mcpmuxd: {e}"))?
    }
}

// ---------------------------------------------------------------------------
// Windows: manage the mcpmuxd process directly
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod imp {
    use super::{DaemonProcess, ServiceStatus};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn daemon_bin() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os("MCPMUX_DAEMON_BIN") {
            let path = PathBuf::from(raw);
            return path.exists().then_some(path);
        }
        let exe = std::env::current_exe().ok()?;
        let sibling = exe.parent()?.join("mcpmuxd.exe");
        sibling.exists().then_some(sibling)
    }

    /// Whether the process `pid` still exists. `tasklist` runs without a
    /// console window: the app is a GUI-subsystem process in release builds.
    fn process_alive(pid: u32) -> bool {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
            .unwrap_or(false)
    }

    /// End the daemon and wait for it to exit. The daemon has no window and
    /// no console, so there is nothing to deliver a graceful close to; its
    /// stdio servers live in its job object and end with it.
    fn terminate(pid: u32) -> Result<(), String> {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        let deadline = std::time::Instant::now() + super::EXIT_TIMEOUT;
        while process_alive(pid) {
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "mcpmuxd.exe (pid {pid}) did not exit within {}s",
                    super::EXIT_TIMEOUT.as_secs()
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Ok(())
    }

    pub fn status(
        attached: bool,
        _data_dir: Option<&Path>,
        process: DaemonProcess,
    ) -> ServiceStatus {
        let bin = daemon_bin();
        ServiceStatus {
            configured: bin.is_some() || process.is_running(),
            attached,
            // "Running" means this data dir's daemon answers on its pipe.
            running: process.is_running(),
            label: Some("mcpmuxd.exe".to_string()),
            plist_path: bin.map(|p| p.to_string_lossy().into_owned()),
        }
    }

    pub fn start(data_dir: Option<&Path>, spawn_check: Result<(), String>) -> Result<(), String> {
        spawn_check?;
        let bin = daemon_bin().ok_or_else(|| {
            "cannot find mcpmuxd.exe (set MCPMUX_DAEMON_BIN or install it next to the app)"
                .to_string()
        })?;
        let dir = data_dir
            .ok_or_else(|| "the daemon data directory is unknown".to_string())?
            .to_string_lossy()
            .into_owned();
        std::process::Command::new(&bin)
            .args(["--data-dir", dir.as_str()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to start mcpmuxd.exe: {e}"))
    }

    pub fn stop(_data_dir: Option<&Path>, process: DaemonProcess) -> Result<(), String> {
        // Only this data dir's daemon; not running is fine.
        match process.target()? {
            Some(pid) => terminate(pid),
            None => Ok(()),
        }
    }

    /// The executable and arguments `pid` was started with, read through
    /// CIM (as /proc is on Linux), so a restart keeps `--key-provider`,
    /// `--port`, `--log-dir` and the rest. The arguments stay one raw string:
    /// Windows hands the command line to the program as is, and re-quoting
    /// split arguments could change what it parses.
    fn command_line(pid: u32) -> Option<(PathBuf, String)> {
        let script = format!(
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
             $p = Get-CimInstance Win32_Process -Filter 'ProcessId={pid}'; \
             if ($p) {{ $p.ExecutablePath; $p.CommandLine }}"
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        let exe = PathBuf::from(lines.next()?);
        let args = super::arguments_of(lines.next()?)?.to_string();
        Some((exe, args))
    }

    fn spawn_raw(exe: &Path, args: &str) -> Result<(), String> {
        let mut command = std::process::Command::new(exe);
        if !args.is_empty() {
            command.raw_arg(args);
        }
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to start mcpmuxd.exe: {e}"))
    }

    pub fn restart(
        data_dir: Option<&Path>,
        process: DaemonProcess,
        spawn_check: Result<(), String>,
    ) -> Result<(), String> {
        let original = match process.target()? {
            Some(pid) => Some(command_line(pid).ok_or_else(|| super::launch_unknown(pid))?),
            None => None,
        };
        // Refuse before stopping the daemon if its replacement would not be
        // reachable. A relaunch with the old command line listens where the
        // old daemon did when that line names its data directory (the pipe
        // is named after it); otherwise the data directory, and the pipe,
        // come from this app's environment. The old one must be gone before
        // the new one takes the lock.
        let names_data_dir = original
            .as_ref()
            .is_some_and(|(_, args)| super::data_dir_arg(&super::windows_words(args)).is_some());
        if !names_data_dir {
            spawn_check.clone()?;
        }
        // Windows does not tell another process's working directory, so a
        // relative path could not be resolved as the daemon resolved it.
        if let Some((flag, value)) = original
            .as_ref()
            .and_then(|(_, args)| super::relative_path_flag(args))
        {
            return Err(format!(
                "mcpmuxd.exe was started with a relative path ({flag} {value}), which a \
                 restart from here could resolve to another directory. Restart it where it \
                 was started, or start it with an absolute path."
            ));
        }
        stop(None, process)?;
        match original {
            Some((exe, args)) => {
                // Another process's environment cannot be read here, so a
                // data directory the old daemon took from MCPMUX_DATA_DIR is
                // named on the new command line: this app's, which the check
                // above found the attached pipe is named after.
                let args = match (names_data_dir, data_dir) {
                    (false, Some(dir)) => format!(
                        "{} --data-dir {}",
                        args.trim_end(),
                        super::quote_windows_arg(&dir.to_string_lossy())
                    ),
                    _ => args,
                };
                spawn_raw(&exe, args.trim_start())
            }
            None => start(data_dir, spawn_check),
        }
    }
}

/// The arguments in a `/proc/<pid>/cmdline`, without the program. Each
/// argument ends with a NUL; only that terminator is dropped, so an empty
/// argument (`--log-dir ""`) stays one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cmdline_args(raw: &[u8]) -> Vec<String> {
    raw.strip_suffix(&[0])
        .unwrap_or(raw)
        .split(|b| *b == 0)
        .skip(1)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
}

/// The refusal for a running daemon whose command line cannot be read:
/// relaunching it with defaults would drop its flags (`--port`,
/// `--key-provider`, ...) after it was already stopped.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
fn launch_unknown(pid: u32) -> String {
    format!(
        "cannot read how mcpmuxd (pid {pid}) was started, so restarting it from here could \
         drop its flags. Restart it where it was started."
    )
}

/// Environment variables mcpmuxd reads: a relaunch passes them as the
/// running daemon had them (its data and runtime dirs, its `PATH` for the
/// servers it spawns, its log filter).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DAEMON_ENV: &[&str] = &[
    "MCPMUX_DATA_DIR",
    "MCPMUX_REGISTRY_URL",
    "RUST_LOG",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "PATH",
];

/// The first path-valued daemon flag in a Windows argument string whose
/// value is relative, as `(flag, value)`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn relative_path_flag(args: &str) -> Option<(&'static str, String)> {
    let words = windows_words(args);
    let absolute = |p: &str| {
        let b = p.as_bytes();
        p.starts_with(r"\\")
            || p.starts_with("//")
            || (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'\\' | b'/'))
    };
    for (i, w) in words.iter().enumerate() {
        for flag in ["--data-dir", "--log-dir"] {
            let value = if w == flag {
                words.get(i + 1).cloned()
            } else {
                w.strip_prefix(flag)
                    .and_then(|rest| rest.strip_prefix('='))
                    .map(str::to_string)
            };
            if let Some(value) = value.filter(|v| !absolute(v)) {
                return Some((flag, value));
            }
        }
    }
    None
}

/// `value` as one Windows command-line argument: quoted, with the
/// backslashes before the closing quote doubled (`\"` would read as a
/// literal quote). A Windows path holds no `"` itself.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn quote_windows_arg(value: &str) -> String {
    let trailing = value.len() - value.trim_end_matches('\\').len();
    format!("\"{value}{}\"", "\\".repeat(trailing))
}

/// A Windows argument string split as Windows does for the common cases:
/// whitespace outside double quotes separates; the quotes are dropped.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_words(args: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in args.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    words.push(std::mem::take(&mut word));
                    any = false;
                }
            }
            c => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(word);
    }
    words
}

/// The arguments part of a Windows command line: what follows the program,
/// which is either quoted or ends at the first whitespace.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn arguments_of(command_line: &str) -> Option<&str> {
    let line = command_line.trim_start();
    let rest = match line.strip_prefix('"') {
        Some(quoted) => &quoted[quoted.find('"')? + 1..],
        None => {
            let end = line.find(char::is_whitespace).unwrap_or(line.len());
            if end == 0 {
                return None;
            }
            &line[end..]
        }
    };
    Some(rest.trim_start())
}

// ---------------------------------------------------------------------------
// Everything else
// ---------------------------------------------------------------------------

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod imp {
    use super::{DaemonProcess, ServiceStatus};
    use std::path::Path;

    pub fn status(
        attached: bool,
        _data_dir: Option<&Path>,
        _process: DaemonProcess,
    ) -> ServiceStatus {
        ServiceStatus {
            configured: false,
            attached,
            running: false,
            label: None,
            plist_path: None,
        }
    }

    pub fn start(_data_dir: Option<&Path>, _spawn_check: Result<(), String>) -> Result<(), String> {
        Err("service control is not supported on this platform".to_string())
    }

    pub fn stop(_data_dir: Option<&Path>, _process: DaemonProcess) -> Result<(), String> {
        Err("service control is not supported on this platform".to_string())
    }

    pub fn restart(
        _data_dir: Option<&Path>,
        _process: DaemonProcess,
        _spawn_check: Result<(), String>,
    ) -> Result<(), String> {
        Err("service control is not supported on this platform".to_string())
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

// Async so Tauri runs them off the main thread; the process work itself runs
// on the blocking pool.

#[tauri::command]
pub async fn service_status(
    app_state: tauri::State<'_, crate::AppState>,
) -> Result<ServiceStatus, String> {
    Ok(status(&app_state).await)
}

#[tauri::command]
pub async fn service_start(app_state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    start(&app_state).await
}

#[tauri::command]
pub async fn service_stop(app_state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    stop(&app_state).await
}

#[tauri::command]
pub async fn service_restart(app_state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    restart(&app_state).await
}

#[cfg(test)]
mod tests {
    use super::{
        arguments_of, cmdline_args, data_dir_arg, job_is_running, job_pid, quote_windows_arg,
        relative_path_flag, same_dir, systemd_words, windows_words,
    };

    #[test]
    fn windows_arguments_are_quoted_safely() {
        assert_eq!(quote_windows_arg(r"D:\mm"), r#""D:\mm""#);
        assert_eq!(quote_windows_arg(r"D:\"), r#""D:\\""#);
        assert_eq!(quote_windows_arg(r"C:\a b\\"), r#""C:\a b\\\\""#);
    }

    #[test]
    fn a_windows_command_line_names_its_data_dir() {
        assert_eq!(
            data_dir_arg(&windows_words(
                r#"--data-dir "C:\Users\a b\mm" --port 45818"#
            )),
            Some(std::path::PathBuf::from(r"C:\Users\a b\mm"))
        );
        assert_eq!(data_dir_arg(&windows_words("--port 45818")), None);
    }

    #[test]
    fn systemd_exec_start_is_unquoted_as_systemd_does() {
        // What `mcpmuxd install` writes for a path with a space and a percent.
        assert_eq!(
            systemd_words(
                r#""/opt/mcpmux/bin/mcpmuxd" --data-dir "/home/a\x20b/100%%" --port 45818"#
            ),
            [
                "/opt/mcpmux/bin/mcpmuxd",
                "--data-dir",
                "/home/a b/100%",
                "--port",
                "45818"
            ]
        );
        assert_eq!(
            systemd_words("/usr/bin/mcpmuxd   '--data-dir=/x y'  "),
            ["/usr/bin/mcpmuxd", "--data-dir=/x y"]
        );
        assert_eq!(systemd_words(r#"a "" b"#), ["a", "", "b"]);
        assert_eq!(systemd_words(r"price$$ \\n"), ["price$", "\\n"]);
    }

    #[test]
    fn the_data_dir_of_a_command_line_is_found() {
        let words = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            data_dir_arg(&words(&["mcpmuxd", "--data-dir", "/srv/a", "--port", "1"])),
            Some(std::path::PathBuf::from("/srv/a"))
        );
        assert_eq!(
            data_dir_arg(&words(&["mcpmuxd", "--data-dir=/srv/b"])),
            Some(std::path::PathBuf::from("/srv/b"))
        );
        assert_eq!(data_dir_arg(&words(&["mcpmuxd", "--port", "1"])), None);
        assert_eq!(data_dir_arg(&words(&["mcpmuxd", "--data-dir"])), None);
    }

    #[test]
    fn same_dir_resolves_what_exists() {
        let dir = std::env::temp_dir().join(format!("mcpmux-same-dir-{}", std::process::id()));
        let a = dir.join("a");
        std::fs::create_dir_all(&a).unwrap();
        let same = same_dir(&a, &dir.join("a").join("..").join("a"));
        let other = same_dir(&a, &dir.join("b"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(same);
        assert!(!other);
        assert!(same_dir(
            std::path::Path::new("/no/such/dir"),
            std::path::Path::new("/no/such/dir")
        ));
    }

    #[test]
    fn proc_cmdline_keeps_empty_arguments() {
        assert_eq!(
            cmdline_args(b"/usr/bin/mcpmuxd\0--log-dir\0\0--port\x005000\0"),
            ["--log-dir", "", "--port", "5000"]
        );
        assert_eq!(cmdline_args(b"/usr/bin/mcpmuxd\0"), Vec::<String>::new());
        assert_eq!(cmdline_args(b""), Vec::<String>::new());
    }

    #[test]
    fn relative_daemon_paths_are_found_in_windows_arguments() {
        assert_eq!(
            relative_path_flag(r#"--data-dir .\mm --port 5000"#),
            Some(("--data-dir", r".\mm".to_string()))
        );
        assert_eq!(
            relative_path_flag(r#"--log-dir=logs"#),
            Some(("--log-dir", "logs".to_string()))
        );
        assert_eq!(
            relative_path_flag(r#"--data-dir "C:\Users\me\mm data" --log-dir \\srv\logs"#),
            None
        );
        assert_eq!(relative_path_flag("--data-dir=D:/mm --port 1"), None);
        assert_eq!(relative_path_flag(""), None);
    }

    #[test]
    fn a_loaded_job_is_running_only_with_a_running_state() {
        let running =
            "gui/501/com.mcpmux.daemon = {\n\tactive count = 1\n\tstate = running\n\tpid = 4242\n}";
        let exited = "gui/501/com.mcpmux.daemon = {\n\tactive count = 0\n\tstate = not running\n\tlast exit code = 1\n}";
        assert!(job_is_running(running));
        assert!(!job_is_running(exited));
        assert!(!job_is_running(""));
        assert_eq!(job_pid(running), Some(4242));
        assert_eq!(job_pid(exited), None);
    }

    #[test]
    fn windows_command_line_arguments_follow_the_program() {
        assert_eq!(
            arguments_of(
                r#""C:\Program Files\McpMux\mcpmuxd.exe" --data-dir "D:\mm data" --port 5000"#
            ),
            Some(r#"--data-dir "D:\mm data" --port 5000"#)
        );
        assert_eq!(
            arguments_of(r"mcpmuxd.exe --key-provider file"),
            Some("--key-provider file")
        );
        assert_eq!(arguments_of(r#""C:\mcpmuxd.exe""#), Some(""));
        assert_eq!(arguments_of("mcpmuxd.exe"), Some(""));
        assert_eq!(arguments_of(r#""C:\unterminated"#), None);
        assert_eq!(arguments_of("   "), None);
    }
}
