//! Bridge between the daemon's control-protocol event stream and the UI.
//!
//! In the attached mode the daemon owns the state, so it is also the one
//! that emits the domain events. The desktop subscribes to that stream and
//! forwards the events to the same frontend channels the local gateway uses,
//! so the UI reacts identically no matter who made the change: the GUI
//! itself, the CLI, or any other client of the daemon.
//!
//! This is what makes "do something in one place and see it in the other"
//! work: a change made through `mcpmux-cli` reaches the daemon, the daemon
//! broadcasts it, and the desktop re-renders.

use std::sync::Arc;

use mcpmux_control_client::SharedControlClient;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::gateway::map_domain_event_to_ui;

/// Emitted when the event stream is (re)established: the UI replaces its
/// server statuses from `get_server_statuses`.
pub const STATUSES_RESYNC_CHANNEL: &str = "server-statuses-resync";

/// Subscribe to the daemon's event stream and forward it to the UI.
///
/// The returned task reconnects on its own: the daemon closes the event
/// connection when it restarts, and the desktop should pick the stream back
/// up instead of going silent until the app is relaunched.
///
/// It also reports the daemon's own comings and goings as gateway events: a
/// daemon that stops or crashes cannot send its stop event, and one that
/// comes back does not replay its start, so without this the UI would show
/// a gateway that is gone as running.
pub fn start_daemon_event_bridge(app_handle: &AppHandle, client: Arc<SharedControlClient>) {
    let app_handle = app_handle.clone();

    tauri::async_runtime::spawn(async move {
        // Reconnect delays: short enough to feel live, long enough not to
        // spin when the daemon is down for good.
        const BACKOFF_SECONDS: [u64; 4] = [1, 2, 5, 10];

        let mut attempt = 0usize;
        // What the UI was last told: `None` before the first check,
        // `Some(None)` for stopped, `Some(Some(url))` for running at `url`.
        let mut reported: Option<Option<String>> = None;

        loop {
            let status = client
                .call_typed::<mcpmux_control::DaemonStatus>(
                    mcpmux_control::Method::Status,
                    serde_json::json!({}),
                )
                .await;
            if let Ok(s) = &status {
                // A daemon that came up (or restarted) after this app
                // attached may log elsewhere (`--log-dir`).
                if let Some(app_state) = app_handle.try_state::<crate::AppState>() {
                    app_state.follow_daemon_log_dir(s.log_dir.as_deref());
                    // Only an explicitly named socket can lead to a daemon
                    // whose data directory is spelled otherwise; Space-file
                    // rows are matched by that exact path.
                    if std::path::Path::new(&s.data_dir) != app_state.data_dir() {
                        tracing::warn!(
                            daemon = %s.data_dir,
                            app = %app_state.data_dir().display(),
                            "[DaemonEvents] the daemon's data directory differs from this app's; \
                             restart the app so Space-file sync uses the daemon's"
                        );
                    }
                }
            }
            let now = status.as_ref().ok().map(|s| s.gateway_url.clone());
            if reported.as_ref() != Some(&now) {
                let event = match &status {
                    Ok(s) => mcpmux_core::DomainEvent::GatewayStarted {
                        url: s.gateway_url.clone(),
                        port: s.port,
                    },
                    Err(_) => mcpmux_core::DomainEvent::GatewayStopped,
                };
                let (channel, payload) = map_domain_event_to_ui(&event);
                if let Err(e) = app_handle.emit(channel, payload) {
                    tracing::warn!(error = %e, "[DaemonEvents] failed to emit the gateway state");
                }
                reported = Some(now);
            }
            if let Err(e) = status {
                let delay = BACKOFF_SECONDS[attempt.min(BACKOFF_SECONDS.len() - 1)];
                attempt += 1;
                tracing::debug!(
                    error = %e,
                    retry_in_seconds = delay,
                    "[DaemonEvents] daemon not answering — retrying"
                );
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                continue;
            }

            let handler = app_handle.clone();
            let ready_handle = app_handle.clone();

            let result = client
                .subscribe_ready(
                    move || {
                        // Subscribed: from here no event is missed. Have the
                        // UI re-read server statuses, which also covers a
                        // restarted daemon whose flow ids start again below
                        // the ones the UI holds.
                        if let Err(e) = ready_handle.emit(STATUSES_RESYNC_CHANNEL, ()) {
                            tracing::warn!(error = %e, "[DaemonEvents] failed to ask the UI to resync");
                        }
                    },
                    move |envelope| {
                    // As the local bridge does: bring the window forward for
                    // a folder that needs mapping (when the prompt is on)
                    // before the sheet opens, or it opens behind other apps.
                    // The setting is read over the socket, so off this
                    // callback.
                    if matches!(
                        envelope.event,
                        mcpmux_core::DomainEvent::WorkspaceNeedsBinding { .. }
                    ) {
                        let handler = handler.clone();
                        let event = envelope.event.clone();
                        tauri::async_runtime::spawn(async move {
                            if crate::commands::gateway::workspace_prompt_enabled(&handler).await {
                                crate::commands::gateway::focus_main_window(&handler);
                            }
                            let (channel, payload) = map_domain_event_to_ui(&event);
                            if let Err(e) = handler.emit(channel, payload) {
                                tracing::warn!(error = %e, "[DaemonEvents] failed to emit event to the UI");
                            }
                        });
                        return;
                    }
                    let (channel, payload) = map_domain_event_to_ui(&envelope.event);
                    if let Err(e) = handler.emit(channel, payload) {
                        tracing::warn!(
                            event = %envelope.event.type_name(),
                            channel,
                            error = %e,
                            "[DaemonEvents] failed to emit event to the UI"
                        );
                    }
                })
                .await;

            match result {
                Ok(()) => {
                    // The daemon closed the stream cleanly. Reconnect, and
                    // reset the backoff: the outage is over. The short pause
                    // keeps a daemon that accepts and drops immediately from
                    // turning this into a hot loop.
                    attempt = 0;
                    tracing::info!("[DaemonEvents] stream ended — reconnecting");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(e) => {
                    let delay = BACKOFF_SECONDS[attempt.min(BACKOFF_SECONDS.len() - 1)];
                    attempt += 1;
                    tracing::warn!(
                        error = %e,
                        retry_in_seconds = delay,
                        "[DaemonEvents] subscription failed — retrying"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                }
            }
        }
    });
}
