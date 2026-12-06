//! Credential management commands
//!
//! IPC commands for reusing configured server inputs across spaces (Issue #227).

use std::collections::HashMap;
use tauri::State;

use mcpmux_core::domain::PriorCredentialSummary;
use mcpmux_core::service::{
    find_prior_credential as find_prior, get_prior_credential_values as get_prior,
};

use crate::state::AppState;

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
