//! Tauri commands for meta-tool approval dialogs.
//!
//! Flow:
//!   1. Gateway's [`ApprovalBroker`] emits `meta-tool-approval-request`
//!      event (see gateway.rs `start_gateway`).
//!   2. React dialog renders it, user picks once/always/deny.
//!   3. Dialog calls [`respond_to_meta_tool_approval`], which resolves the
//!      broker's oneshot channel and unblocks the calling tool.

use std::sync::Arc;

use mcpmux_gateway::services::ApprovalDecision;
use serde::Serialize;
use tauri::State;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::commands::gateway::GatewayAppState;
use crate::AppState;

/// App-settings key for the global "require approval for tool-management
/// writes" switch. Persisted (survives restart); the gateway restores it onto
/// the in-memory broker on every start.
const REQUIRE_APPROVAL_KEY: &str = "meta_tools.require_approval";

#[derive(Debug, Serialize)]
pub struct MetaToolGrantEntry {
    pub client_id: String,
    pub tool_name: String,
    /// The tool action the grant covers (e.g. `create`), if the tool has one.
    pub action: Option<String>,
    /// The Space the grant applies to (`None` for writes with no single Space).
    pub space_id: Option<String>,
}

/// Resolve a pending approval dialog.
///
/// `decision` is one of `"allow_once" | "always_for_this_session_and_client" | "deny"`.
/// Called from the React dialog. If the broker doesn't recognize the
/// request_id (e.g. it already timed out), returns a no-op success so the
/// UI can close its dialog cleanly.
#[tauri::command]
pub async fn respond_to_meta_tool_approval(
    request_id: String,
    client_id: String,
    tool_name: String,
    decision: String,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<bool, String> {
    let decision = match decision.as_str() {
        "allow_once" => ApprovalDecision::AllowOnce,
        "always_for_this_session_and_client" => ApprovalDecision::AlwaysForThisSessionAndClient,
        "deny" => ApprovalDecision::Deny,
        other => return Err(format!("unknown decision: {other}")),
    };

    let broker = {
        let state = gateway_state.read().await;
        state.approval_broker.clone()
    };
    let Some(broker) = broker else {
        warn!("[meta-tool] respond called but gateway is not running");
        return Ok(false);
    };

    // client_id is opaque (UUID for preset clients, OAuth client_metadata
    // URL for DCR clients like Claude Code). The broker treats it as a
    // hash key only.
    let resolved = broker.respond(&request_id, &client_id, &tool_name, decision);
    info!(
        %request_id,
        %client_id,
        tool = %tool_name,
        ?decision,
        resolved,
        "[meta-tool] approval decision recorded"
    );
    Ok(resolved)
}

/// List every active "always allow from this client for this tool" grant.
///
/// Entries are session-only (cleared on gateway restart by design). The
/// Connections page uses this to show a revoke list.
#[tauri::command]
pub async fn list_meta_tool_grants(
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<Vec<MetaToolGrantEntry>, String> {
    let broker = {
        let state = gateway_state.read().await;
        state.approval_broker.clone()
    };
    let Some(broker) = broker else {
        return Ok(vec![]);
    };
    Ok(broker
        .list_always_allow()
        .into_iter()
        .map(
            |(client_id, tool_name, action, space_id)| MetaToolGrantEntry {
                client_id,
                tool_name,
                action,
                space_id: space_id.map(|id| id.to_string()),
            },
        )
        .collect())
}

/// Revoke one "always allow" entry, as listed.
#[tauri::command]
pub async fn revoke_meta_tool_grant(
    client_id: String,
    tool_name: String,
    action: Option<String>,
    space_id: Option<String>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<bool, String> {
    let space_id = space_id
        .map(|id| uuid::Uuid::parse_str(&id).map_err(|e| format!("invalid space id: {e}")))
        .transpose()?;
    let broker = {
        let state = gateway_state.read().await;
        state.approval_broker.clone()
    };
    let Some(broker) = broker else {
        return Ok(false);
    };
    Ok(broker.revoke_always_allow(&(client_id, tool_name, action, space_id)))
}

/// Why the approval switch cannot change while attached to mcpmuxd.
const ATTACHED_APPROVAL: &str = "Attached to mcpmuxd: its tool-management writes always need \
     approval, and it has no approval dialog, so they are refused. This switch applies to a \
     desktop running its own gateway.";

/// Whether write meta-tools currently require approval (default `true`).
/// Reads the persisted setting so the UI shows the right state even before
/// the gateway has started.
#[tauri::command]
pub async fn get_meta_tools_require_approval(
    app_state: State<'_, AppState>,
) -> Result<bool, String> {
    // mcpmuxd always requires approval, and has no dialog to give it.
    if app_state.is_attached() {
        return Ok(true);
    }
    let stored = app_state
        .settings_repository
        .get(REQUIRE_APPROVAL_KEY)
        .await
        .map_err(|e| e.to_string())?;
    // Default ON: a missing setting means "require approval".
    Ok(stored.map(|v| v != "false").unwrap_or(true))
}

/// Set the global "require approval for tool-management writes" switch.
///
/// `required = false` makes every `mcpmux_*` write auto-approve without a
/// dialog — the user's explicit "trust this machine" choice. Persisted to app
/// settings AND applied to the live broker (if the gateway is running) so it
/// takes effect immediately and survives restart.
#[tauri::command]
pub async fn set_meta_tools_require_approval(
    required: bool,
    app_state: State<'_, AppState>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<bool, String> {
    // The daemon's gateway does not read this setting: storing it there
    // would show a switch that changes nothing.
    if app_state.is_attached() {
        return Err(ATTACHED_APPROVAL.to_string());
    }
    app_state
        .settings_repository
        .set(REQUIRE_APPROVAL_KEY, &required.to_string())
        .await
        .map_err(|e| e.to_string())?;

    let broker = {
        let state = gateway_state.read().await;
        state.approval_broker.clone()
    };
    if let Some(broker) = broker {
        broker.set_require_approval(required);
    }
    warn!(required, "[meta-tool] require-approval switch updated");
    Ok(required)
}
