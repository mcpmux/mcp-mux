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
//!   since Windows service support is not part of the daemon yet.
//!
//! When nothing is discoverable, `configured` is false and the UI hides the
//! controls instead of offering a button that cannot work.

use serde::Serialize;
use std::path::Path;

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

/// Report whether the daemon can be controlled and whether it runs.
pub(crate) fn status(attached: bool, data_dir: Option<&Path>) -> ServiceStatus {
    imp::status(attached, data_dir)
}

/// Start the daemon.
pub(crate) fn start(data_dir: Option<&Path>) -> Result<(), String> {
    imp::start(data_dir)
}

/// Stop the daemon.
pub(crate) fn stop(data_dir: Option<&Path>) -> Result<(), String> {
    imp::stop(data_dir)
}

/// Restart the daemon so it picks up settings such as the port.
pub(crate) fn restart(data_dir: Option<&Path>) -> Result<(), String> {
    imp::restart(data_dir)
}

// ---------------------------------------------------------------------------
// macOS: launchd agent
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod imp {
    use super::ServiceStatus;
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

    fn is_running(label: &str) -> bool {
        launchctl(&["print".into(), format!("gui/{}/{label}", uid())])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn status(attached: bool, _data_dir: Option<&Path>) -> ServiceStatus {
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
        let running = is_running(&label);
        ServiceStatus {
            configured: true,
            attached,
            running,
            label: Some(label),
            plist_path: Some(plist.to_string_lossy().into_owned()),
        }
    }

    pub fn start(_data_dir: Option<&Path>) -> Result<(), String> {
        let plist = plist_path().ok_or_else(|| {
            "no McpMux service was found (expected a launchd agent under ~/Library/LaunchAgents)"
                .to_string()
        })?;
        let out = launchctl(&[
            "bootstrap".into(),
            format!("gui/{}", uid()),
            plist.to_string_lossy().into_owned(),
        ])?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if err.contains("already") || err.contains("Bootstrap failed: 5") {
                Ok(())
            } else {
                Err(err)
            }
        }
    }

    pub fn stop(_data_dir: Option<&Path>) -> Result<(), String> {
        let plist =
            plist_path().ok_or_else(|| "no McpMux service was found to stop".to_string())?;
        let label = label_of(&plist);
        let out = launchctl(&["bootout".into(), format!("gui/{}/{label}", uid())])?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if err.contains("No such process") || err.contains("not find service") {
                Ok(())
            } else {
                Err(err)
            }
        }
    }

    pub fn restart(_data_dir: Option<&Path>) -> Result<(), String> {
        let plist =
            plist_path().ok_or_else(|| "no McpMux service was found to restart".to_string())?;
        let label = label_of(&plist);
        if is_running(&label) {
            let out = launchctl(&[
                "kickstart".into(),
                "-k".into(),
                format!("gui/{}/{label}", uid()),
            ])?;
            if out.status.success() {
                return Ok(());
            }
            let _ = stop(None);
        }
        start(None)
    }
}

// ---------------------------------------------------------------------------
// Linux: systemd --user, with a process fallback
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod imp {
    use super::ServiceStatus;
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

    fn daemon_bin() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os("MCPMUX_DAEMON_BIN") {
            let path = PathBuf::from(raw);
            return path.exists().then_some(path);
        }
        let exe = std::env::current_exe().ok()?;
        let sibling = exe.parent()?.join("mcpmuxd");
        sibling.exists().then_some(sibling)
    }

    fn process_running() -> bool {
        std::process::Command::new("pgrep")
            .args(["-x", "mcpmuxd"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    pub fn status(attached: bool, _data_dir: Option<&Path>) -> ServiceStatus {
        if unit_available() {
            let name = unit();
            let running = systemctl(&["is-active", "--quiet", name.as_str()])
                .map(|o| o.status.success())
                .unwrap_or(false);
            return ServiceStatus {
                configured: true,
                attached,
                running,
                label: Some(name),
                plist_path: unit_file().map(|p| p.to_string_lossy().into_owned()),
            };
        }
        let Some(bin) = daemon_bin() else {
            return ServiceStatus {
                configured: false,
                attached,
                running: false,
                label: None,
                plist_path: None,
            };
        };
        ServiceStatus {
            configured: true,
            attached,
            running: process_running(),
            label: Some("mcpmuxd (process)".to_string()),
            plist_path: Some(bin.to_string_lossy().into_owned()),
        }
    }

    pub fn start(data_dir: Option<&Path>) -> Result<(), String> {
        if unit_available() {
            let name = unit();
            let out = systemctl(&["start", name.as_str()])?;
            return if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            };
        }
        spawn_daemon(data_dir)
    }

    pub fn stop(_data_dir: Option<&Path>) -> Result<(), String> {
        if unit_available() {
            let name = unit();
            let out = systemctl(&["stop", name.as_str()])?;
            return if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            };
        }
        // Process fallback: SIGTERM via pkill; not running is fine.
        let _ = std::process::Command::new("pkill")
            .args(["-x", "mcpmuxd"])
            .status();
        Ok(())
    }

    pub fn restart(data_dir: Option<&Path>) -> Result<(), String> {
        if unit_available() {
            let name = unit();
            let out = systemctl(&["restart", name.as_str()])?;
            return if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            };
        }
        stop(None)?;
        start(data_dir)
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
        // `setsid -f` detaches the daemon from this process/terminal.
        std::process::Command::new("setsid")
            .arg("-f")
            .arg(&bin)
            .args(["--data-dir", dir.as_str()])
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
    use super::ServiceStatus;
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

    fn process_running() -> bool {
        std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq mcpmuxd.exe", "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("mcpmuxd.exe"))
            .unwrap_or(false)
    }

    pub fn status(attached: bool, _data_dir: Option<&Path>) -> ServiceStatus {
        let bin = daemon_bin();
        let configured = bin.is_some() || process_running();
        ServiceStatus {
            configured,
            attached,
            running: process_running(),
            label: Some("mcpmuxd.exe".to_string()),
            plist_path: bin.map(|p| p.to_string_lossy().into_owned()),
        }
    }

    pub fn start(data_dir: Option<&Path>) -> Result<(), String> {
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
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to start mcpmuxd.exe: {e}"))
    }

    pub fn stop(_data_dir: Option<&Path>) -> Result<(), String> {
        // Not running is fine.
        let _ = std::process::Command::new("taskkill")
            .args(["/IM", "mcpmuxd.exe", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        Ok(())
    }

    pub fn restart(data_dir: Option<&Path>) -> Result<(), String> {
        stop(None)?;
        start(data_dir)
    }
}

// ---------------------------------------------------------------------------
// Everything else
// ---------------------------------------------------------------------------

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod imp {
    use super::ServiceStatus;
    use std::path::Path;

    pub fn status(attached: bool, _data_dir: Option<&Path>) -> ServiceStatus {
        ServiceStatus {
            configured: false,
            attached,
            running: false,
            label: None,
            plist_path: None,
        }
    }

    pub fn start(_data_dir: Option<&Path>) -> Result<(), String> {
        Err("service control is not supported on this platform".to_string())
    }

    pub fn stop(_data_dir: Option<&Path>) -> Result<(), String> {
        Err("service control is not supported on this platform".to_string())
    }

    pub fn restart(_data_dir: Option<&Path>) -> Result<(), String> {
        Err("service control is not supported on this platform".to_string())
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn service_status(app_state: tauri::State<'_, crate::AppState>) -> ServiceStatus {
    status(app_state.is_attached(), Some(app_state.data_dir()))
}

#[tauri::command]
pub fn service_start(app_state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    start(Some(app_state.data_dir()))
}

#[tauri::command]
pub fn service_stop(app_state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    stop(Some(app_state.data_dir()))
}

#[tauri::command]
pub fn service_restart(app_state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    restart(Some(app_state.data_dir()))
}
