//! Prior credential discovery and reuse service (Issue #227)
//!
//! Enables detecting and reusing user-configured server inputs from prior
//! installations in other Spaces without duplicating secret storage into a
//! shared entity and without exposing OAuth tokens from `credential_repository`.

use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::domain::PriorCredentialSummary;
use crate::repository::{InstalledServerRepository, SpaceRepository};

/// Find if the same server has been installed/configured with non-empty inputs
/// in another Space.
///
/// When `requested_keys` is provided, only installations that have at least one
/// non-empty value for those keys are considered, and `available_keys` reports
/// only the matching keys. OAuth tokens stored in `credential_repository` are
/// deliberately excluded.
pub async fn find_prior_credential(
    installed_server_repo: &dyn InstalledServerRepository,
    space_repo: &dyn SpaceRepository,
    current_space_id: &str,
    server_id: &str,
    requested_keys: Option<&[String]>,
) -> anyhow::Result<Option<PriorCredentialSummary>> {
    let filter: Option<HashSet<&str>> = match requested_keys {
        Some(keys) if keys.is_empty() => return Ok(None),
        Some(keys) => Some(keys.iter().map(String::as_str).collect()),
        None => None,
    };

    let matching_installs = installed_server_repo.list_by_server_id(server_id).await?;

    struct Candidate {
        space_id: String,
        available_keys: Vec<String>,
        updated_at: Option<DateTime<Utc>>,
    }

    let mut candidates: Vec<Candidate> = Vec::new();

    for installed in matching_installs {
        if installed.server_id != server_id || installed.space_id == current_space_id {
            continue;
        }

        let mut available_keys: Vec<String> = installed
            .input_values
            .iter()
            .filter(|(k, v)| {
                if let Some(ref allowed) = filter {
                    if !allowed.contains(k.as_str()) {
                        return false;
                    }
                }
                !v.trim().is_empty()
            })
            .map(|(k, _)| k.clone())
            .collect();

        if !available_keys.is_empty() {
            available_keys.sort();
            candidates.push(Candidate {
                space_id: installed.space_id,
                available_keys,
                updated_at: Some(installed.updated_at),
            });
        }
    }

    if candidates.is_empty() {
        return Ok(None);
    }

    // Prefer the candidate covering the most requested keys, breaking ties by
    // most recently updated and then deterministically by space_id.
    candidates.sort_by(|a, b| {
        b.available_keys
            .len()
            .cmp(&a.available_keys.len())
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.space_id.cmp(&b.space_id))
    });
    let best = candidates.remove(0);

    // Resolve Space name
    let space_name = if let Ok(uuid) = Uuid::parse_str(&best.space_id) {
        space_repo
            .get(&uuid)
            .await?
            .map(|s| s.name)
            .unwrap_or_else(|| best.space_id.clone())
    } else {
        best.space_id.clone()
    };

    Ok(Some(PriorCredentialSummary {
        source_space_id: best.space_id,
        source_space_name: space_name,
        server_id: server_id.to_string(),
        available_keys: best.available_keys,
        updated_at: best.updated_at,
    }))
}

/// Fetch decrypted input values from the source Space for the given server,
/// restricted to `requested_keys`.
///
/// This is invoked ONLY when the user clicks "[ Use ]" on the reuse nudge.
/// OAuth tokens in `credential_repository` are never read or returned.
pub async fn get_prior_credential_values(
    installed_server_repo: &dyn InstalledServerRepository,
    source_space_id: &str,
    server_id: &str,
    requested_keys: &[String],
) -> anyhow::Result<HashMap<String, String>> {
    let mut values = HashMap::new();
    if requested_keys.is_empty() {
        return Ok(values);
    }

    let allowed: HashSet<&str> = requested_keys.iter().map(String::as_str).collect();

    if let Some(installed) = installed_server_repo
        .get_by_server_id(source_space_id, server_id)
        .await?
    {
        for (k, v) in installed.input_values {
            if allowed.contains(k.as_str()) && !v.trim().is_empty() {
                values.insert(k, v);
            }
        }
    }

    Ok(values)
}
