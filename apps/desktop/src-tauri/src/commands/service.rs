//! Control of the McpMux daemon service on macOS (launchd).
//!
//! In attached mode the MCP gateway lives inside `mcpmuxd`, managed by a
//! launchd agent. The desktop can start, stop and restart that agent so the
//! user can free the port or apply a port change without leaving the app.
//!
//! The agent is discovered from `MCPMUX_SERVICE_PLIST` or the conventional
//! `~/Library/LaunchAgents/com.mcpmux.daemon.plist`. When no such file exists
//! the controls report `configured = false` and the UI hides them, so this is
//! a no-op on machines where the daemon is managed some other way.

use serde::Serialize;
use std::path::{Path, PathBuf};

/// Default launchd label used by the local install.
pub const DEFAULT_LABEL: &str = "com.mcpmux.daemon";

/// What the UI needs to render the service controls.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    /// True when a launchd agent was found and can be controlled.
    pub configured: bool,
    /// True when the app is attached to a daemon (so the gateway is the daemon's).
    pub attached: bool,
    /// True when the launchd job is currently running.
    pub running: bool,
    /// Resolved launchd label.
    pub label: Option<String>,
    /// Path to the plist backing the agent.
    pub plist_path: Option<String>,
}

/// Locate the launchd plist for the daemon, if any.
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

#[cfg(target_os = "macos")]
fn uid() -> u32 {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(501)
}

#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
fn launchctl(args: &[String]) -> Result<std::process::Output, String> {
    std::process::Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| format!("failed to run launchctl: {e}"))
}

#[cfg(target_os = "macos")]
fn is_running(label: &str) -> bool {
    launchctl(&["print".into(), format!("gui/{}/{label}", uid())])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Report whether the daemon service can be controlled and whether it runs.
pub(crate) fn status(attached: bool) -> ServiceStatus {
    let Some(plist) = plist_path() else {
        return ServiceStatus {
            configured: false,
            attached,
            running: false,
            label: None,
            plist_path: None,
        };
    };

    #[cfg(target_os = "macos")]
    {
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
    #[cfg(not(target_os = "macos"))]
    {
        ServiceStatus {
            configured: false,
            attached,
            running: false,
            label: Some(DEFAULT_LABEL.to_string()),
            plist_path: Some(plist.to_string_lossy().into_owned()),
        }
    }
}

/// Start the daemon agent (loads the launchd job).
pub(crate) fn start() -> Result<(), String> {
    let plist = plist_path().ok_or_else(|| {
        "no McpMux service was found (expected a launchd agent under ~/Library/LaunchAgents)"
            .to_string()
    })?;

    #[cfg(target_os = "macos")]
    {
        let out = launchctl(&[
            "bootstrap".into(),
            format!("gui/{}", uid()),
            plist.to_string_lossy().into_owned(),
        ])?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            // Bootstrapping an already-loaded job is not an error for us.
            if err.contains("already") || err.contains("Bootstrap failed: 5") {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = plist;
        Err("service control is only available on macOS".to_string())
    }
}

/// Stop the daemon agent. `bootout` prevents `KeepAlive` from restarting it.
pub(crate) fn stop() -> Result<(), String> {
    let plist = plist_path().ok_or_else(|| "no McpMux service was found to stop".to_string())?;

    #[cfg(target_os = "macos")]
    {
        let label = label_of(&plist);
        let out = launchctl(&["bootout".into(), format!("gui/{}/{label}", uid())])?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            // Already stopped.
            if err.contains("No such process") || err.contains("not find service") {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = plist;
        Err("service control is only available on macOS".to_string())
    }
}

/// Restart the daemon agent so it picks up settings such as the port.
pub(crate) fn restart() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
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
            // Fall back to bootout + bootstrap below.
            let _ = stop();
        }
        start()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("service control is only available on macOS".to_string())
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn service_status(app_state: tauri::State<'_, crate::AppState>) -> ServiceStatus {
    status(app_state.is_attached())
}

#[tauri::command]
pub fn service_start() -> Result<(), String> {
    start()
}

#[tauri::command]
pub fn service_stop() -> Result<(), String> {
    stop()
}

#[tauri::command]
pub fn service_restart() -> Result<(), String> {
    restart()
}
