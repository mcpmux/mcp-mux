//! Credential management commands
//!
//! IPC commands for:
//! - Reusing configured server inputs across Spaces (Issue #227)
//! - Managing central credential profiles and secrets across Spaces

use std::collections::HashMap;
use tauri::State;
use uuid::Uuid;

use mcpmux_core::domain::PriorCredentialSummary;
use mcpmux_core::service::{
    find_prior_credential as find_prior, get_prior_credential_values as get_prior,
    CredentialProfileService,
};
use mcpmux_core::{CredentialProfile, CredentialProfileSummary};

use crate::state::AppState;

fn make_service(state: &AppState) -> CredentialProfileService {
    CredentialProfileService::new(
        state.credential_profile_repository.clone(),
        state.installed_server_repository.clone(),
    )
}

/// Find if the same server has been installed/configured with non-empty inputs
/// in another Space.
///
/// Returns the best matching prior configuration (without secret values).
#[tauri::command]
pub async fn find_prior_credential(
    state: State<'_, AppState>,
    space_id: String,
    server_id: String,
    input_ids: Option<Vec<String>>,
) -> Result<Option<PriorCredentialSummary>, String> {
    find_prior(
        &*state.installed_server_repository,
        state.space_service.repository().as_ref(),
        &space_id,
        &server_id,
        input_ids.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())
}

/// Fetch decrypted input values from the source Space for the given server,
/// restricted strictly to `input_ids`.
///
/// This is invoked ONLY when the user clicks "[ Use ]" on the reuse nudge.
/// OAuth tokens stored in `credential_repository` are never exposed.
#[tauri::command]
pub async fn get_prior_credential_values(
    state: State<'_, AppState>,
    source_space_id: String,
    server_id: String,
    input_ids: Vec<String>,
) -> Result<HashMap<String, String>, String> {
    get_prior(
        &*state.installed_server_repository,
        &source_space_id,
        &server_id,
        &input_ids,
    )
    .await
    .map_err(|e| e.to_string())
}

/// List all credential profiles as summaries (with usage count and configured keys).
#[tauri::command]
pub async fn list_credential_profiles(
    state: State<'_, AppState>,
) -> Result<Vec<CredentialProfileSummary>, String> {
    let service = make_service(&state);
    service
        .list_summaries()
        .await
        .map_err(|e| format!("Failed to list credential profiles: {e}"))
}

/// List credential profiles for a specific MCP server definition ID.
#[tauri::command]
pub async fn get_credential_profiles_for_server(
    state: State<'_, AppState>,
    server_id: String,
) -> Result<Vec<CredentialProfileSummary>, String> {
    let service = make_service(&state);
    service
        .list_summaries_for_server(&server_id)
        .await
        .map_err(|e| format!("Failed to list credential profiles for server {server_id}: {e}"))
}

/// Get a full credential profile by ID (including decrypted values).
#[tauri::command]
pub async fn get_credential_profile(
    state: State<'_, AppState>,
    id: Uuid,
) -> Result<CredentialProfile, String> {
    let service = make_service(&state);
    service
        .get(&id)
        .await
        .map_err(|e| format!("Failed to get credential profile {id}: {e}"))?
        .ok_or_else(|| format!("Credential profile not found: {id}"))
}

/// Create a new credential profile.
#[tauri::command]
pub async fn create_credential_profile(
    state: State<'_, AppState>,
    name: String,
    server_id: String,
    server_name: Option<String>,
    values: HashMap<String, String>,
) -> Result<CredentialProfile, String> {
    let service = make_service(&state);
    service
        .create(name, server_id, server_name, values)
        .await
        .map_err(|e| format!("Failed to create credential profile: {e}"))
}

/// Update an existing credential profile.
#[tauri::command]
pub async fn update_credential_profile(
    state: State<'_, AppState>,
    id: Uuid,
    name: String,
    values: HashMap<String, String>,
) -> Result<CredentialProfile, String> {
    let service = make_service(&state);
    service
        .update(&id, name, values)
        .await
        .map_err(|e| format!("Failed to update credential profile: {e}"))
}

/// Delete a credential profile by ID.
#[tauri::command]
pub async fn delete_credential_profile(state: State<'_, AppState>, id: Uuid) -> Result<(), String> {
    let service = make_service(&state);
    service
        .delete(&id)
        .await
        .map_err(|e| format!("Failed to delete credential profile: {e}"))
}
