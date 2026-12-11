//! Space management commands
//!
//! IPC commands for managing spaces (isolated environments). There's no
//! "active space" — gateway routing is decided per reported workspace
//! root via `WorkspaceBinding`, with the `is_default` Space as the
//! built-in fallback. The desktop UI tracks which space the user is
//! viewing in its own Zustand store (frontend-only state).

use mcpmux_core::{
    application::UserSpaceSyncService, validate_workspace_root, Space, SpaceBaseDir,
    WorkspaceRootValidation,
};
use std::sync::Arc;
use tauri::{AppHandle, State};
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;

use crate::commands::gateway::GatewayAppState;
use crate::state::AppState;
use crate::tray;

/// List all spaces.
#[tauri::command]
pub async fn list_spaces(state: State<'_, AppState>) -> Result<Vec<Space>, String> {
    tracing::info!("[list_spaces] Command invoked");

    let spaces = state.space_service().list().await.map_err(|e| {
        tracing::error!("[list_spaces] Error: {}", e);
        e.to_string()
    })?;

    tracing::info!("[list_spaces] Returning {} spaces", spaces.len());
    for space in &spaces {
        tracing::info!("[list_spaces] Space: {} ({})", space.name, space.id);
    }

    Ok(spaces)
}

/// Get a space by ID.
#[tauri::command]
pub async fn get_space(id: String, state: State<'_, AppState>) -> Result<Option<Space>, String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .space_service()
        .get(&uuid)
        .await
        .map_err(|e| e.to_string())
}

/// Default space configuration template
const DEFAULT_SPACE_CONFIG: &str = r#"{
  "mcpServers": {
  }
}
"#;

/// Create a new space.
#[tauri::command]
pub async fn create_space(
    name: String,
    icon: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<Space, String> {
    let space = state
        .space_service()
        .create(name.clone(), icon.clone())
        .await
        .map_err(|e| e.to_string())?;

    // Create default config file for the space (spaces_dir already exists via AppState::new)
    let config_path = state.space_config_path(&space.id.to_string())?;

    // Under the lock every Space-file edit holds: the daemon this app may be
    // attached to could be writing the file this moment. The Space exists
    // already, so a busy lock must not fail the command (a retry would make
    // a second one): the default file is optional, and reading the config
    // creates it.
    match mcpmux_core::lock_space_files(state.spaces_dir()).await {
        Ok(_files) => {
            if !config_path.exists() {
                std::fs::write(&config_path, DEFAULT_SPACE_CONFIG)
                    .map_err(|e| format!("Failed to create config file: {}", e))?;
                info!(
                    "[create_space] Created config file: {}",
                    config_path.display()
                );
            }
        }
        Err(e) => warn!(
            "[create_space] Skipped the default config file for {}: {}",
            space.id, e
        ),
    }

    // Emit domain event if gateway is running
    let gw_state = gateway_state.read().await;
    if let Some(ref gw) = gw_state.gateway_state {
        let gw = gw.read().await;
        gw.emit_domain_event(mcpmux_core::DomainEvent::SpaceCreated {
            space_id: space.id,
            name: space.name.clone(),
            icon: icon.clone(),
        });
    }

    // Update system tray menu to show the new space
    // Only reached if both space creation and config file writing succeeded
    if let Err(e) = tray::update_tray_spaces(&app, &state).await {
        warn!("Failed to update tray menu: {}", e);
    }

    info!("[create_space] Space '{}' created successfully", space.name);

    Ok(space)
}

/// Rename a space. A name is presentation metadata only: it never changes
/// workspace bindings, gateway routing, or the servers contained in the Space.
#[tauri::command]
pub async fn rename_space(
    id: String,
    name: String,
    app: AppHandle,
    state: State<'_, AppState>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<Space, String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    let name = name.trim();
    if name.is_empty() {
        return Err("Space name cannot be empty".to_string());
    }

    let space = state
        .space_service()
        .rename(&uuid, name.to_string())
        .await
        .map_err(|e| e.to_string())?;

    let gw_state = gateway_state.read().await;
    if let Some(ref gw) = gw_state.gateway_state {
        let gw = gw.read().await;
        gw.emit_domain_event(mcpmux_core::DomainEvent::SpaceUpdated {
            space_id: space.id,
            name: space.name.clone(),
        });
    }

    // The tray exposes Space names, so keep it in sync with the persisted update.
    if let Err(e) = tray::update_tray_spaces(&app, &state).await {
        warn!(error = %e, "Failed to update tray menu after renaming Space");
    }

    info!(space_id = %space.id, name = %space.name, "[rename_space] Space renamed");

    Ok(space)
}

/// Delete a space.
#[tauri::command]
pub async fn delete_space(
    id: String,
    app: AppHandle,
    state: State<'_, AppState>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;

    state
        .space_service()
        .delete(&uuid)
        .await
        .map_err(|e| e.to_string())?;

    // Emit domain event if gateway is running
    let gw_state = gateway_state.read().await;
    if let Some(ref gw) = gw_state.gateway_state {
        let gw = gw.read().await;
        gw.emit_domain_event(mcpmux_core::DomainEvent::SpaceDeleted { space_id: uuid });
    }

    // Update system tray menu to remove the deleted space
    // Only reached if space deletion from DB succeeded
    if let Err(e) = tray::update_tray_spaces(&app, &state).await {
        warn!("Failed to update tray menu: {}", e);
    }

    info!("[delete_space] Space '{}' deleted successfully", uuid);

    Ok(())
}

/// Open space configuration file in external editor
#[tauri::command]
pub async fn open_space_config_file(
    space_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let config_path = state.space_config_path(&space_id)?;

    if !config_path.exists() {
        return Err(format!(
            "Space config file not found: {}",
            config_path.display()
        ));
    }

    // Open with the OS default handler via the opener plugin — never via a
    // shell. The previous `cmd /C start <path>` form let cmd.exe interpret
    // metacharacters in the (then-unvalidated) path: OS command injection.
    tauri_plugin_opener::open_path(&config_path, None::<&str>)
        .map_err(|e| format!("Failed to open file: {}", e))
}

/// Read space configuration file
#[tauri::command]
pub async fn read_space_config(
    space_id: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let config_path = state.space_config_path(&space_id)?;

    // Under the lock every Space-file edit holds: the daemon this app may be
    // attached to could be writing the file this moment.
    let _files = mcpmux_core::lock_space_files(state.spaces_dir())
        .await
        .map_err(|e| e.to_string())?;
    // Create default config if it doesn't exist (for spaces created before this feature)
    if !config_path.exists() {
        std::fs::write(&config_path, DEFAULT_SPACE_CONFIG)
            .map_err(|e| format!("Failed to create config file: {}", e))?;
        info!(
            "[read_space_config] Created default config file: {}",
            config_path.display()
        );
    }

    std::fs::read_to_string(&config_path).map_err(|e| format!("Failed to read config file: {}", e))
}

/// Save space configuration file
#[tauri::command]
pub async fn save_space_config(
    space_id: String,
    content: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let config_path = state.space_config_path(&space_id)?;

    // Validate JSON before saving
    serde_json::from_str::<serde_json::Value>(&content)
        .map_err(|e| format!("Invalid JSON: {}", e))?;

    // Write and sync under the lock every Space-file edit holds (a daemon
    // this app is attached to edits the same files).
    let _files = mcpmux_core::lock_space_files(state.spaces_dir())
        .await
        .map_err(|e| e.to_string())?;
    std::fs::write(&config_path, content)
        .map_err(|e| format!("Failed to write config file: {}", e))?;

    // Do not rely solely on the debounced file watcher. The UI reloads immediately
    // after this command returns, so sync the just-saved file into InstalledServer
    // records synchronously to avoid stale/missing custom-server state.
    let sync_service = UserSpaceSyncService::new(state.installed_server_repository.clone());
    let sync_result = sync_service
        .sync_from_file(&space_id, &config_path)
        .await
        .map_err(|e| format!("Failed to sync custom server config: {}", e))?;

    if sync_result.has_changes() {
        info!(
            "[save_space_config] Synced custom server config: {} added, {} updated, {} removed",
            sync_result.added.len(),
            sync_result.updated.len(),
            sync_result.removed.len()
        );
    }

    Ok(())
}

/// Remove a server from the space configuration file
#[tauri::command]
pub async fn remove_server_from_config(
    space_id: String,
    server_id: String,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let config_path = state.space_config_path(&space_id)?;

    // Read, change and write under the lock every Space-file edit holds (a
    // daemon this app is attached to edits the same files).
    let _files = mcpmux_core::lock_space_files(state.spaces_dir())
        .await
        .map_err(|e| e.to_string())?;

    // If config file doesn't exist, nothing to remove
    if !config_path.exists() {
        return Ok(false);
    }

    // Read current config
    let content = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("Failed to read config file: {}", e))?;

    // Parse as JSON
    let mut config: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("Failed to parse config: {}", e))?;

    // Get mcpServers object
    let servers = config.get_mut("mcpServers").and_then(|v| v.as_object_mut());

    if let Some(servers) = servers {
        // Check if server exists
        if servers.remove(&server_id).is_some() {
            // Write back the modified config
            let new_content = serde_json::to_string_pretty(&config)
                .map_err(|e| format!("Failed to serialize config: {}", e))?;

            std::fs::write(&config_path, new_content)
                .map_err(|e| format!("Failed to write config file: {}", e))?;

            info!(
                "[remove_server_from_config] Removed server '{}' from space '{}'",
                server_id, space_id
            );
            return Ok(true);
        }
    }

    Ok(false)
}

/// Refresh the system tray menu to reflect current spaces
#[tauri::command]
pub async fn refresh_tray_menu(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    tray::update_tray_spaces(&app, &state)
        .await
        .map_err(|e| format!("Failed to update tray menu: {}", e))
}

// ---------------------------------------------------------------------------
// Space base directories — scope a workspace root to a Space by folder prefix.
// A reported root at or under a base dir falls back to that Space's Starter
// (and scopes the meta-tools / mapping popup to it). Takes effect on a
// connected client's next request.
// ---------------------------------------------------------------------------

/// List a Space's configured base directories.
#[tauri::command]
pub async fn list_space_base_dirs(
    space_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<SpaceBaseDir>, String> {
    let uuid = Uuid::parse_str(&space_id).map_err(|e| e.to_string())?;
    state
        .space_base_dir_repository
        .list_by_space(&uuid)
        .await
        .map_err(|e| e.to_string())
}

/// Add a base directory to a Space. The path is validated (must be an absolute
/// folder) and normalized before storing; an error is returned if it's already
/// claimed by another Space.
#[tauri::command]
pub async fn add_space_base_dir(
    space_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<SpaceBaseDir, String> {
    let uuid = Uuid::parse_str(&space_id).map_err(|e| e.to_string())?;

    let normalized = match validate_workspace_root(&path) {
        WorkspaceRootValidation::Ok { normalized } => normalized,
        WorkspaceRootValidation::Empty => return Err("Pick a folder first.".to_string()),
        WorkspaceRootValidation::Invalid { reason } => return Err(reason),
    };

    info!(
        "[add_space_base_dir] space={} path={} (normalized {})",
        space_id, path, normalized
    );
    state
        .space_base_dir_repository
        .add(&uuid, &normalized)
        .await
        .map_err(|e| e.to_string())
}

/// Remove a base directory (by its row id).
#[tauri::command]
pub async fn remove_space_base_dir(id: String, state: State<'_, AppState>) -> Result<(), String> {
    state
        .space_base_dir_repository
        .remove(&id)
        .await
        .map_err(|e| e.to_string())
}
