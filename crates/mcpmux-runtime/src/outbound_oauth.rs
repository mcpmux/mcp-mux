//! Shared pre-registered (outbound) OAuth client management used by both the
//! desktop app and the headless `mcpmuxd` daemon.
//!
//! Centralizes:
//! - Callback port resolution for reads: the port a sign-in would bind, probed
//!   (bound and released, never kept); a new fallback port is saved only when no
//!   candidate is free even after a stopping gateway would have released one
//! - PR #299 credential-profile-aware HTTP transport URL resolution + HTTPS/loopback check
//! - Zero-decryption `get_summary()` lookups before `get()` (prevents master-key-reset lockout)
//! - Same-`client_id` guard on secret preservation (prevents silent cross-app secret carryover)
//! - Partial-update preservation of `token_endpoint_auth_method` and `redirect_host`
//! - Changes under the server's registration lock (an in-flight OAuth exchange or
//!   refresh can't clobber them), saving before the teardown; a teardown that
//!   doesn't finish stays pending, so the next Save of the same client finishes it
//! - Unconditional `ServerManager` + feature-availability reset (works for disabled servers
//!   and when the gateway is stopped)

use std::fmt;

use mcpmux_core::{
    branding, normalize_preregistered_redirect_host, normalize_preregistered_scopes,
    normalize_token_endpoint_auth_method, validate_auth_method_secret_combination,
    validate_preregistered_client_id, validate_preregistered_client_secret, AppSettingsRepository,
    InstalledServer, OutboundOAuthClientSummary, OutboundOAuthRegistration, TransportConfig,
};
use mcpmux_gateway::pool::transport::resolution::resolve_transport_config;
use mcpmux_gateway::pool::{checked_oauth_url, extract_origin, RegistrationGuards};
use mcpmux_gateway::{FeatureService, OutboundOAuthManager, PoolService, ServerKey, ServerManager};
use thiserror::Error;
use tracing::{info, warn};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::Runtime;

/// Errors returned by shared outbound OAuth client operations.
#[derive(Debug, Error)]
pub enum OutboundOAuthError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Internal(String),
    /// The change was partly applied (e.g. the new client was saved but the
    /// sign-out of the previous one failed): callers still announce it, so
    /// what is shown matches what is stored.
    #[error("{0}")]
    Incomplete(String),
}

/// App setting recording that a saved client's sign-out of the previous one
/// has not finished, keyed by Space and server.
fn sign_out_pending_key(space_id: Uuid, server_id: &str) -> String {
    format!("oauth.client_sign_out_pending.{space_id}.{server_id}")
}

/// Forget a pending sign-out once one has finished.
async fn finish_pending_sign_out(settings: &dyn AppSettingsRepository, key: &str) {
    if let Err(e) = settings.delete(key).await {
        // Kept, it only makes the next Save sign out once more
        warn!(
            "[OutboundOAuth] Failed to clear the pending sign-out marker: {}",
            e
        );
    }
}

/// Input for saving a pre-registered OAuth client.
pub struct SetOutboundOAuthClientInput {
    pub client_id: String,
    /// Optional client secret. When `None` and `clear_client_secret` is `false`,
    /// an existing user-configured secret is preserved ONLY when `client_id` is
    /// unchanged.
    pub client_secret: Option<Zeroizing<String>>,
    /// Explicitly clear a previously saved client secret (switch to public client).
    pub clear_client_secret: bool,
    /// Optional token endpoint auth method override (`auto`, `client_secret_post`,
    /// `client_secret_basic`, `none`). `None` preserves the existing user-configured
    /// override on updates; `Some("auto")` / `Some("")` explicitly resets to auto.
    pub token_endpoint_auth_method: Option<String>,
    /// Preferred loopback callback host (`localhost` default or `127.0.0.1`).
    pub redirect_host: Option<String>,
    /// Scopes to request, separated by spaces. `None` keeps the
    /// existing user-configured override on updates; `Some("")` removes it
    /// (request the scopes the server advertises).
    pub scopes: Option<String>,
}

impl fmt::Debug for SetOutboundOAuthClientInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetOutboundOAuthClientInput")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[redacted]"),
            )
            .field("clear_client_secret", &self.clear_client_secret)
            .field(
                "token_endpoint_auth_method",
                &self.token_endpoint_auth_method,
            )
            .field("redirect_host", &self.redirect_host)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Optional live gateway handles available to the caller (all `None` when the
/// desktop gateway is currently stopped).
#[derive(Default)]
pub struct OutboundOAuthRuntimeHandles<'a> {
    pub pool_service: Option<&'a PoolService>,
    pub server_manager: Option<&'a ServerManager>,
    pub feature_service: Option<&'a FeatureService>,
}

/// Resolve the OAuth loopback callback port sign-ins use, for the redirect URI
/// users register, without starting the callback server.
///
/// The live callback server's port when one is running; otherwise the port it
/// would bind if it started now, in its own order (persisted
/// `oauth.callback_port` or 45819, then 45819, then the saved fallback port),
/// found by briefly binding each. When none is free, even after a stopping
/// gateway would have released its port, a new fallback port is saved, which
/// the server then binds.
pub async fn resolve_oauth_callback_port(
    settings_repo: &dyn AppSettingsRepository,
    pool_service: Option<&PoolService>,
) -> u16 {
    if let Some(pool) = pool_service {
        if !pool.is_shutting_down() {
            return pool
                .oauth_manager()
                .planned_callback_port(Some(settings_repo))
                .await;
        }
    }
    OutboundOAuthManager::plan_callback_port(Some(settings_repo)).await
}

/// Whether the gateway must not listen on `port`: the OAuth callback server
/// needs it (its port, or the default one), and the redirect URL users
/// register would stop matching if the gateway took it.
///
/// Pass the live gateway's pool when there is one: its running callback
/// server then reports its own port, instead of a probe finding that port
/// taken and saving a new fallback port.
pub async fn is_reserved_for_oauth_callbacks(
    settings_repo: &dyn AppSettingsRepository,
    pool_service: Option<&PoolService>,
    port: u16,
) -> bool {
    port == branding::DEFAULT_OAUTH_CALLBACK_PORT
        || port == resolve_oauth_callback_port(settings_repo, pool_service).await
}

/// Verify that `installed`'s cached definition declares an HTTP transport,
/// without resolving inputs or linked credential profiles.
fn ensure_http_transport(
    installed: &InstalledServer,
    server_id: &str,
) -> Result<(), OutboundOAuthError> {
    let definition = installed.get_definition().ok_or_else(|| {
        OutboundOAuthError::Invalid(format!("Server '{server_id}' has no cached definition"))
    })?;
    match definition.transport {
        TransportConfig::Http { .. } => Ok(()),
        TransportConfig::Stdio { .. } => Err(OutboundOAuthError::Invalid(
            "Pre-registered OAuth clients are only supported for HTTP servers".to_string(),
        )),
    }
}

/// Verify that `installed` uses an HTTP transport (resolving any linked PR #299
/// `CredentialProfile` placeholders) and that the resolved URL is a concrete
/// `https://` or loopback `http://` endpoint with no unresolved `${input:...}`
/// templates.
async fn resolve_http_server_url(
    runtime: &Runtime,
    installed: &InstalledServer,
    server_id: &str,
) -> Result<String, OutboundOAuthError> {
    let definition = installed.get_definition().ok_or_else(|| {
        OutboundOAuthError::Invalid(format!("Server '{server_id}' has no cached definition"))
    })?;

    let resolved_transport = resolve_transport_config(
        &definition.transport,
        installed,
        Some(runtime.repositories.credential_profile.as_ref()),
        Some(runtime.data_dir.as_path()),
    )
    .await
    .map_err(|e| {
        OutboundOAuthError::Internal(format!("Failed to resolve server transport: {e}"))
    })?;

    let raw_url = resolved_transport.url().ok_or_else(|| {
        OutboundOAuthError::Invalid(
            "Pre-registered OAuth clients are only supported for HTTP servers".to_string(),
        )
    })?;

    if raw_url.trim().is_empty() {
        return Err(OutboundOAuthError::Invalid(
            "Server URL is empty; configure the server URL before saving OAuth credentials"
                .to_string(),
        ));
    }

    if raw_url.contains("${input:") || raw_url.contains("${") {
        return Err(OutboundOAuthError::Invalid(
            "Server URL contains unresolved input placeholders; configure required server inputs \
             before saving pre-registered OAuth client credentials"
                .to_string(),
        ));
    }

    let parsed = checked_oauth_url(raw_url).ok_or_else(|| {
        OutboundOAuthError::Invalid(
            "Pre-registered OAuth client credentials require an https:// server URL \
             (or http:// on localhost/loopback)"
                .to_string(),
        )
    })?;

    Ok(parsed.into())
}

/// Tear down live connections, pending OAuth flows, stored tokens, cached
/// availability, and in-memory `ServerManager` state for `server_id`.
/// Returns whether the server was signed in (it had tokens, or was connected).
///
/// Call it while holding [`lock_client_registration`]: an OAuth exchange or
/// refresh in flight then can't write until the change is done, and is
/// superseded when the lock is released.
async fn reset_server_oauth_runtime(
    runtime: &Runtime,
    space_id: Uuid,
    server_id: &str,
    installed: &InstalledServer,
    handles: &OutboundOAuthRuntimeHandles<'_>,
) -> Result<bool, OutboundOAuthError> {
    let space_id_str = space_id.to_string();

    if let Some(pool) = handles.pool_service {
        pool.remove_instance(space_id, server_id);
        pool.oauth_manager()
            .cancel_flow_for_space(space_id, server_id);
    }

    // Every step runs even when an earlier one fails; the first failure is
    // returned at the end.
    let mut failure = None;
    let mut was_signed_in = installed.oauth_connected;
    match runtime
        .repositories
        .credential
        .clear_tokens(&space_id, server_id)
        .await
    {
        Ok(cleared) => was_signed_in |= cleared,
        Err(e) => {
            failure.get_or_insert(OutboundOAuthError::Internal(format!(
                "Failed to clear OAuth tokens for '{server_id}': {e}"
            )));
        }
    }

    if let Err(e) = runtime
        .repositories
        .installed_server
        .set_oauth_connected(&installed.id, false)
        .await
    {
        failure.get_or_insert(OutboundOAuthError::Internal(format!(
            "Failed to reset OAuth connection state for '{server_id}': {e}"
        )));
    }

    // Mark cached server features unavailable unconditionally — including when
    // the server is disabled or the desktop gateway is stopped.
    if let Some(feature_service) = handles.feature_service {
        if let Err(e) = feature_service
            .mark_unavailable(&space_id_str, server_id)
            .await
        {
            warn!(
                space_id = %space_id,
                server_id = %server_id,
                "[OutboundOAuth] Failed to mark features unavailable via FeatureService: {}",
                e
            );
        }
    } else if let Err(e) = runtime
        .repositories
        .server_feature_core
        .mark_unavailable(&space_id_str, server_id)
        .await
    {
        warn!(
            space_id = %space_id,
            server_id = %server_id,
            "[OutboundOAuth] Failed to mark features unavailable in repository: {}",
            e
        );
    }

    // Reset ServerManager unconditionally so disabled servers stuck in
    // Authenticating are also cleared.
    if let Some(manager) = handles.server_manager {
        let key = ServerKey::new(space_id, server_id);
        if installed.enabled {
            manager.set_auth_required(&key, None).await;
        } else {
            manager.set_disconnected(&key).await;
        }
    }

    failure.map_or(Ok(was_signed_in), Err)
}

/// A pre-registered OAuth client [`set_preregistered_oauth_client`] saved.
/// Holds no `client_secret`.
#[derive(Debug)]
pub struct SavedOutboundOAuthClient {
    pub summary: OutboundOAuthClientSummary,
    pub callback_port: u16,
    /// Saving signed the server out of its previous client: it needs a new
    /// sign-in before it can connect.
    pub reauth_required: bool,
}

/// Save or update a pre-registered OAuth client for an installed HTTP server.
pub async fn set_preregistered_oauth_client(
    runtime: &Runtime,
    space_id: Uuid,
    server_id: &str,
    input: SetOutboundOAuthClientInput,
    handles: OutboundOAuthRuntimeHandles<'_>,
) -> Result<SavedOutboundOAuthClient, OutboundOAuthError> {
    // Resolved before the server's lock is taken: probing the callback ports
    // can take over a second, which would hold up the server's token saves,
    // and nothing the lock guards decides the port.
    let callback_port = resolve_oauth_callback_port(
        runtime.repositories.app_settings.as_ref(),
        handles.pool_service,
    )
    .await;

    // Held from the reads of the server and its current client until the new
    // client is written: a sign-in, refresh, disable or logout can't change
    // them in between. Upgraded to a registration lock (superseding the
    // server's sign-ins and connections) only once a changed client is saved,
    // so a rejected or failed Set leaves them alone.
    let lock = RegistrationGuards::shared().lock(space_id, server_id).await;

    let space_id_str = space_id.to_string();
    let installed = runtime
        .repositories
        .installed_server
        .get_by_server_id(&space_id_str, server_id)
        .await
        .map_err(|e| OutboundOAuthError::Internal(format!("Failed to load installed server: {e}")))?
        .ok_or_else(|| {
            OutboundOAuthError::NotFound(format!(
                "Server '{server_id}' is not installed in space {space_id}"
            ))
        })?;

    let server_url = resolve_http_server_url(runtime, &installed, server_id).await?;

    let client_id =
        validate_preregistered_client_id(&input.client_id).map_err(OutboundOAuthError::Invalid)?;
    if input.clear_client_secret && input.client_secret.is_some() {
        return Err(OutboundOAuthError::Invalid(
            "Cannot provide both client_secret and clear_client_secret".to_string(),
        ));
    }
    let validated_secret: Option<Zeroizing<String>> = match input.client_secret.as_deref() {
        Some(raw) => Some(Zeroizing::new(
            validate_preregistered_client_secret(raw).map_err(OutboundOAuthError::Invalid)?,
        )),
        None => None,
    };

    let repo = &runtime.repositories.backend_oauth;
    // Zero-decryption metadata lookup first so replacing or clearing an
    // undecryptable secret (e.g. after a master key reset) is never blocked.
    let existing_summary = repo.get_summary(&space_id, server_id).await.map_err(|e| {
        OutboundOAuthError::Internal(format!("Failed to load existing OAuth client: {e}"))
    })?;

    let existing_is_user = existing_summary.as_ref().is_some_and(|s| s.user_configured);
    let secret_from_input = validated_secret.is_some();

    let effective_secret: Option<Zeroizing<String>> = if input.clear_client_secret {
        None
    } else if validated_secret.is_some() {
        validated_secret
    } else if existing_is_user
        && existing_summary
            .as_ref()
            .is_some_and(|s| s.has_client_secret)
    {
        let existing_client_id = existing_summary
            .as_ref()
            .map(|s| s.client_id.as_str())
            .unwrap_or_default();
        if existing_client_id != client_id {
            return Err(OutboundOAuthError::Invalid(
                "client_id changed while a client_secret is saved; provide the new client_secret \
                 or set clear_client_secret=true to remove the previous secret"
                    .to_string(),
            ));
        }

        // Only decrypt the stored secret when preserving it for the SAME client_id.
        let existing = repo.get(&space_id, server_id).await.map_err(|e| {
            OutboundOAuthError::Invalid(format!(
                "Existing saved client_secret could not be decrypted ({e}); provide a new \
                 client_secret or set clear_client_secret=true to replace it"
            ))
        })?;
        existing
            .and_then(|r| r.client_secret.clone())
            .map(Zeroizing::new)
    } else {
        None
    };

    // Preserve existing token_endpoint_auth_method on partial updates when omitted
    // (`None`). Passing `Some("auto")` or `Some("")` explicitly resets to `None`.
    let auth_method = match input.token_endpoint_auth_method.as_deref() {
        Some(raw) => {
            normalize_token_endpoint_auth_method(Some(raw)).map_err(OutboundOAuthError::Invalid)?
        }
        // Kept on partial updates, unless it contradicts the secret this update
        // sets or clears (e.g. `client_secret_post` after `--clear-secret`):
        // then auto-detect.
        None if existing_is_user => existing_summary
            .as_ref()
            .and_then(|s| s.token_endpoint_auth_method.clone())
            .filter(|kept| {
                validate_auth_method_secret_combination(Some(kept), effective_secret.is_some())
                    .is_ok()
            }),
        None => None,
    };

    validate_auth_method_secret_combination(auth_method.as_deref(), effective_secret.is_some())
        .map_err(OutboundOAuthError::Invalid)?;

    // Like the auth method: kept on partial updates when omitted.
    let scopes = match input.scopes.as_deref() {
        Some(raw) => normalize_preregistered_scopes(raw).map_err(OutboundOAuthError::Invalid)?,
        None if existing_is_user => existing_summary.as_ref().and_then(|s| s.scopes.clone()),
        None => None,
    };

    let default_host = existing_summary
        .as_ref()
        .filter(|s| s.user_configured)
        .map(|s| s.callback_host())
        .unwrap_or(branding::OAUTH_CALLBACK_HOST_LOCALHOST);
    let redirect_host =
        normalize_preregistered_redirect_host(input.redirect_host.as_deref(), default_host)
            .map_err(OutboundOAuthError::Invalid)?;

    let redirect_uri = branding::oauth_callback_uri_for_host(redirect_host, callback_port);

    // A previous Save whose sign-out did not finish already stored the client
    // being saved, so it looks unchanged: this Save must sign out regardless,
    // or the previous client's tokens would survive it.
    let settings = runtime.repositories.app_settings.as_ref();
    let sign_out_key = sign_out_pending_key(space_id, server_id);
    let sign_out_pending = settings
        .get(&sign_out_key)
        .await
        .map_err(|e| {
            OutboundOAuthError::Internal(format!("Failed to read the OAuth sign-out state: {e}"))
        })?
        .is_some();

    // Whether the tokens stored now were issued to the client being saved: same
    // server origin, client_id, secret, auth method and scopes as the saved
    // custom client. (After the server moved to another origin, its tokens must
    // never be sent there.)
    let existing_user_client = existing_summary.as_ref().filter(|s| s.user_configured);
    let mut credentials_unchanged = !sign_out_pending
        && existing_user_client.is_some_and(|s| {
            extract_origin(&s.server_url).is_some()
                && extract_origin(&s.server_url) == extract_origin(&server_url)
                && s.client_id == client_id
                && s.token_endpoint_auth_method == auth_method
                && s.scopes == scopes
                && s.has_client_secret == effective_secret.is_some()
        });
    if credentials_unchanged && secret_from_input {
        // A secret was entered: unchanged only if it is the one saved
        let saved = repo.get(&space_id, server_id).await.ok().flatten();
        let saved_secret = saved.as_ref().and_then(|r| r.client_secret.as_deref());
        credentials_unchanged = saved_secret == effective_secret.as_deref().map(String::as_str);
    }

    // The same client keeps the authorization-server metadata its sign-in cached
    let kept_metadata = if credentials_unchanged {
        repo.get(&space_id, server_id)
            .await
            .ok()
            .flatten()
            .and_then(|saved| saved.metadata.clone())
    } else {
        None
    };

    let now = chrono::Utc::now();
    let registration = OutboundOAuthRegistration {
        id: Uuid::new_v4(),
        space_id,
        server_id: server_id.to_string(),
        server_url,
        client_id,
        client_secret: effective_secret.as_ref().map(|s| (**s).clone()),
        client_secret_expires_at: None,
        token_endpoint_auth_method: auth_method,
        redirect_uri: Some(redirect_uri),
        metadata: kept_metadata,
        user_configured: true,
        scopes,
        created_at: now,
        updated_at: now,
    };

    if !credentials_unchanged {
        // Recorded before the new client is saved, and removed only once the
        // sign-out below has finished: a Save after a failed (or interrupted)
        // sign-out then signs out too.
        settings.set(&sign_out_key, "1").await.map_err(|e| {
            OutboundOAuthError::Internal(format!("Failed to save OAuth client credentials: {e}"))
        })?;
    }

    repo.save(&registration).await.map_err(|e| {
        OutboundOAuthError::Internal(format!("Failed to save OAuth client credentials: {e}"))
    })?;

    let reauth_required = if credentials_unchanged {
        // The tokens were issued to this same client: the connection, and a
        // sign-in in progress, stay. (One that finishes with the old redirect
        // host doesn't overwrite the new one: see `record_accepted_redirect_uri`.)
        drop(lock);
        false
    } else {
        // Then tear down the live instance, pending OAuth flows and the old
        // client's tokens. Saved first so a failed save leaves the server signed
        // in with its old client; the lock keeps a sign-in or refresh in flight
        // from writing in between.
        let _registration_lock = RegistrationGuards::shared().upgrade(space_id, server_id, lock);
        let was_signed_in =
            reset_server_oauth_runtime(runtime, space_id, server_id, &installed, &handles)
                .await
                .map_err(|e| {
                    OutboundOAuthError::Incomplete(format!(
                        "Saved the new OAuth client, but signing out of the previous one did \
                         not finish ({e}); save it again to finish"
                    ))
                })?;
        finish_pending_sign_out(settings, &sign_out_key).await;
        was_signed_in
    };

    info!(
        space_id = %space_id,
        server_id = %server_id,
        has_secret = registration.client_secret.is_some(),
        redirect_host = %redirect_host,
        "[OutboundOAuth] Saved pre-registered OAuth client"
    );

    // Callers announce the change (ServerConfigUpdated) on the gateway's event
    // channel, which also reaches the runtime bus: emitting here too would
    // deliver it twice.
    Ok(SavedOutboundOAuthClient {
        summary: OutboundOAuthClientSummary::from(registration),
        callback_port,
        reauth_required,
    })
}

/// Clear a server's outbound OAuth client registration and revert to automatic
/// CIMD/DCR discovery. Rejects non-HTTP (e.g. stdio) servers.
///
/// Returns the resolved `callback_port`.
pub async fn clear_preregistered_oauth_client(
    runtime: &Runtime,
    space_id: Uuid,
    server_id: &str,
    handles: OutboundOAuthRuntimeHandles<'_>,
) -> Result<u16, OutboundOAuthError> {
    // Reads under the server's lock, so a Set still writing, or a disable, is
    // seen. Upgraded to a registration lock only when there is a client to
    // clear: that supersedes the server's sign-ins and connections.
    let lock = RegistrationGuards::shared().lock(space_id, server_id).await;

    let space_id_str = space_id.to_string();
    let installed = runtime
        .repositories
        .installed_server
        .get_by_server_id(&space_id_str, server_id)
        .await
        .map_err(|e| OutboundOAuthError::Internal(format!("Failed to load installed server: {e}")))?
        .ok_or_else(|| {
            OutboundOAuthError::NotFound(format!(
                "Server '{server_id}' is not installed in space {space_id}"
            ))
        })?;

    // Reject stdio servers before touching pool instances, tokens, or ServerManager.
    // Only the cached definition's transport kind is checked: resolving the full
    // transport would decrypt a linked credential profile, and an unreadable
    // profile (e.g. after a master key reset) must not block clearing the client.
    ensure_http_transport(&installed, server_id)?;

    // Looked up once the server's lock is released: probing the callback
    // ports can take over a second, and nothing the lock guards decides it.
    let callback_port = || async {
        resolve_oauth_callback_port(
            runtime.repositories.app_settings.as_ref(),
            handles.pool_service,
        )
        .await
    };

    // Without a custom client there is nothing to clear: an automatic
    // (DCR/CIMD) client and its tokens stay, and so does the connection.
    let has_custom_client = runtime
        .repositories
        .backend_oauth
        .get_summary(&space_id, server_id)
        .await
        .map_err(|e| OutboundOAuthError::Internal(format!("Failed to read OAuth client: {e}")))?
        .is_some_and(|summary| summary.user_configured);
    if !has_custom_client {
        drop(lock);
        info!(
            space_id = %space_id,
            server_id = %server_id,
            "[OutboundOAuth] No custom OAuth client to clear"
        );
        return Ok(callback_port().await);
    }
    let registration_lock = RegistrationGuards::shared().upgrade(space_id, server_id, lock);

    // Tear down live instance, pending OAuth flows, and tokens before deleting,
    // holding the registration lock so a sign-in that started earlier can't
    // write the registration back after it is deleted.
    reset_server_oauth_runtime(runtime, space_id, server_id, &installed, &handles)
        .await
        .map_err(|e| OutboundOAuthError::Incomplete(e.to_string()))?;
    finish_pending_sign_out(
        runtime.repositories.app_settings.as_ref(),
        &sign_out_pending_key(space_id, server_id),
    )
    .await;

    runtime
        .repositories
        .backend_oauth
        .delete(&space_id, server_id)
        .await
        .map_err(|e| {
            OutboundOAuthError::Incomplete(format!(
                "Signed out, but the OAuth client credentials could not be cleared: {e}"
            ))
        })?;
    drop(registration_lock);

    info!(
        space_id = %space_id,
        server_id = %server_id,
        "[OutboundOAuth] Cleared OAuth client registration"
    );

    Ok(callback_port().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    use mcpmux_core::{
        AuthConfig, CredentialProfile, CredentialProfileRepository, HostingType, InstalledServer,
        OutboundOAuthRegistration, OutboundOAuthRepository, ServerDefinition, ServerSource, Space,
        TransportConfig, TransportMetadata,
    };
    use mcpmux_storage::{
        generate_master_key, FieldEncryptor, SqliteCredentialProfileRepository,
        SqliteOutboundOAuthRepository,
    };

    use crate::{KeyProviderPolicy, RuntimeBuilder};

    async fn test_runtime() -> (tempfile::TempDir, Arc<Runtime>, Space) {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let policy = KeyProviderPolicy::Auto;
        #[cfg(not(windows))]
        let policy = KeyProviderPolicy::File;
        let runtime = RuntimeBuilder::new()
            .with_data_dir(dir.path())
            .with_key_provider_policy(policy)
            .with_jwt_secret_loading(false)
            .build()
            .await
            .unwrap();
        let space = Space::new("Test Space");
        runtime.repositories.space.create(&space).await.unwrap();
        (dir, runtime, space)
    }

    fn http_definition(id: &str, url: &str) -> ServerDefinition {
        ServerDefinition {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            alias: None,
            icon: None,
            categories: vec![],
            transport: TransportConfig::Http {
                url: url.to_string(),
                headers: HashMap::new(),
                metadata: TransportMetadata::default(),
            },
            auth: Some(AuthConfig::Oauth { instructions: None }),
            installation: None,
            publisher: None,
            source: ServerSource::default(),
            badges: vec![],
            hosting_type: HostingType::default(),
            license: None,
            license_url: None,
            capabilities: None,
            sponsored: None,
            media: None,
            changelog_url: None,
        }
    }

    async fn install_http_server(
        runtime: &Runtime,
        space: &Space,
        id: &str,
        url: &str,
        enabled: bool,
        credential_profile_id: Option<Uuid>,
    ) -> InstalledServer {
        let def = http_definition(id, url);
        let mut installed =
            InstalledServer::new(space.id.to_string(), id.to_string()).with_definition(&def);
        installed.enabled = enabled;
        installed.credential_profile_id = credential_profile_id;
        runtime
            .repositories
            .installed_server
            .install(&installed)
            .await
            .unwrap();
        installed
    }

    #[tokio::test]
    async fn resolve_callback_port_follows_the_callback_server_order() {
        let (_dir, runtime, _space) = test_runtime().await;
        let settings = runtime.repositories.app_settings.as_ref();
        let free_port = || {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };

        // Ignores an invalid "0"
        settings.set("oauth.callback_port", "0").await.unwrap();
        assert_ne!(resolve_oauth_callback_port(settings, None).await, 0);

        // A free persisted port is used, and nothing stays bound
        let preferred = free_port();
        settings
            .set("oauth.callback_port", &preferred.to_string())
            .await
            .unwrap();
        assert_eq!(resolve_oauth_callback_port(settings, None).await, preferred);
        let held = std::net::TcpListener::bind(("127.0.0.1", preferred))
            .expect("resolving keeps no listener");

        // With the preferred and default ports taken, the saved fallback port
        let _hold_default =
            std::net::TcpListener::bind(("127.0.0.1", branding::DEFAULT_OAUTH_CALLBACK_PORT)).ok();
        let fallback = free_port();
        settings
            .set("oauth.callback_fallback_port", &fallback.to_string())
            .await
            .unwrap();
        assert_eq!(resolve_oauth_callback_port(settings, None).await, fallback);

        // A candidate a stopping gateway releases shortly is still the one shown,
        // and nothing is saved
        let hold_fallback = std::net::TcpListener::bind(("127.0.0.1", fallback)).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(hold_fallback);
        });
        assert_eq!(resolve_oauth_callback_port(settings, None).await, fallback);
        release.join().unwrap();
        assert_eq!(
            settings.get("oauth.callback_fallback_port").await.unwrap(),
            Some(fallback.to_string())
        );

        // With no candidate free for longer (another app holds them), a new port
        // is saved as the fallback, so the callback server binds the port shown
        let _hold_fallback = std::net::TcpListener::bind(("127.0.0.1", fallback)).unwrap();
        let planned = resolve_oauth_callback_port(settings, None).await;
        assert!(![preferred, fallback, branding::DEFAULT_OAUTH_CALLBACK_PORT].contains(&planned));
        assert_eq!(
            settings.get("oauth.callback_fallback_port").await.unwrap(),
            Some(planned.to_string())
        );
        assert_eq!(
            settings.get("oauth.callback_port").await.unwrap(),
            Some(preferred.to_string()),
            "the preferred port is never replaced"
        );
        drop(held);
    }

    #[tokio::test]
    async fn set_resolves_credential_profile_url_and_rejects_unresolved_or_insecure_urls() {
        let (_dir, runtime, space) = test_runtime().await;

        // 1. Plaintext remote http:// rejected
        install_http_server(
            &runtime,
            &space,
            "plain-http",
            "http://remote.example.com/mcp",
            true,
            None,
        )
        .await;
        let err = set_preregistered_oauth_client(
            &runtime,
            space.id,
            "plain-http",
            SetOutboundOAuthClientInput {
                client_id: "cid".to_string(),
                client_secret: None,
                clear_client_secret: false,
                token_endpoint_auth_method: None,
                redirect_host: None,
                scopes: None,
            },
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect_err("non-loopback http:// must be rejected");
        assert!(matches!(err, OutboundOAuthError::Invalid(_)));

        // 2. Unresolved ${input:...} placeholder rejected
        install_http_server(
            &runtime,
            &space,
            "templated",
            "https://${input:TENANT}.example.com/mcp",
            true,
            None,
        )
        .await;
        let err = set_preregistered_oauth_client(
            &runtime,
            space.id,
            "templated",
            SetOutboundOAuthClientInput {
                client_id: "cid".to_string(),
                client_secret: None,
                clear_client_secret: false,
                token_endpoint_auth_method: None,
                redirect_host: None,
                scopes: None,
            },
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect_err("unresolved template must be rejected");
        assert!(matches!(err, OutboundOAuthError::Invalid(_)));

        // 3. Linked PR #299 CredentialProfile resolves ${input:TENANT} cleanly
        let mut profile_vals = HashMap::new();
        profile_vals.insert("TENANT".to_string(), "acme".to_string());
        let profile = CredentialProfile::new("Acme", "templated-profile", profile_vals);
        runtime
            .repositories
            .credential_profile
            .save(&profile)
            .await
            .unwrap();
        install_http_server(
            &runtime,
            &space,
            "templated-profile",
            "https://${input:TENANT}.example.com/mcp",
            true,
            Some(profile.id),
        )
        .await;

        let SavedOutboundOAuthClient { summary, .. } = set_preregistered_oauth_client(
            &runtime,
            space.id,
            "templated-profile",
            SetOutboundOAuthClientInput {
                client_id: "profile-cid".to_string(),
                client_secret: Some(Zeroizing::new("profile-secret".to_string())),
                clear_client_secret: false,
                token_endpoint_auth_method: Some("client_secret_post".to_string()),
                redirect_host: None,
                scopes: None,
            },
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect("profile-backed URL should resolve and succeed");
        assert_eq!(summary.server_url, "https://acme.example.com/mcp");
        assert!(summary.user_configured);
        assert!(summary.has_client_secret);
    }

    #[tokio::test]
    async fn set_replaces_or_clears_undecryptable_existing_secret_without_lockout() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "hubspot",
            "https://mcp.hubspot.com/",
            false,
            None,
        )
        .await;

        // Write a row encrypted under a DIFFERENT master key so runtime's repo.get() fails
        let wrong_key = Arc::new(FieldEncryptor::new(&generate_master_key().unwrap()).unwrap());
        let wrong_repo = SqliteOutboundOAuthRepository::new(runtime.database.clone(), wrong_key);
        OutboundOAuthRepository::save(
            &wrong_repo,
            &OutboundOAuthRegistration::new(
                space.id,
                "hubspot",
                "https://mcp.hubspot.com/",
                "old-id",
                "http://localhost:45819/oauth2redirect",
            )
            .with_client_secret(Some("undecryptable-secret".to_string()))
            .with_user_configured(false),
        )
        .await
        .unwrap();

        assert!(runtime
            .repositories
            .backend_oauth
            .get(&space.id, "hubspot")
            .await
            .is_err());

        // Replacing with a new secret must succeed without calling get() on the broken row!
        let SavedOutboundOAuthClient { summary, .. } = set_preregistered_oauth_client(
            &runtime,
            space.id,
            "hubspot",
            SetOutboundOAuthClientInput {
                client_id: "recovered-id".to_string(),
                client_secret: Some(Zeroizing::new("recovered-secret".to_string())),
                clear_client_secret: false,
                token_endpoint_auth_method: None,
                redirect_host: None,
                scopes: None,
            },
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect("saving a new secret over an undecryptable row must not be locked out");
        assert!(summary.user_configured);
        assert_eq!(summary.client_id, "recovered-id");
        assert!(summary.has_client_secret);

        // And the recovered row is now readable under the current master key
        let saved = runtime
            .repositories
            .backend_oauth
            .get(&space.id, "hubspot")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.client_secret.as_deref(), Some("recovered-secret"));
    }

    #[tokio::test]
    async fn scope_override_is_normalized_kept_on_partial_updates_and_removable() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "scoped",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;
        let input = |scopes: Option<&str>| SetOutboundOAuthClientInput {
            client_id: "cid".to_string(),
            client_secret: None,
            clear_client_secret: false,
            token_endpoint_auth_method: None,
            redirect_host: None,
            scopes: scopes.map(str::to_string),
        };
        let set = |scopes: Option<&'static str>| {
            set_preregistered_oauth_client(
                &runtime,
                space.id,
                "scoped",
                input(scopes),
                OutboundOAuthRuntimeHandles::default(),
            )
        };

        let SavedOutboundOAuthClient { summary, .. } =
            set(Some("contacts.read  offline_access\ncontacts.read"))
                .await
                .unwrap();
        assert_eq!(
            summary.scopes.as_deref(),
            Some("contacts.read offline_access")
        );

        // Omitted: kept
        let SavedOutboundOAuthClient { summary, .. } = set(None).await.unwrap();
        assert_eq!(
            summary.scopes.as_deref(),
            Some("contacts.read offline_access")
        );
        let stored = runtime
            .repositories
            .backend_oauth
            .get(&space.id, "scoped")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.scope_override(),
            Some(vec![
                "contacts.read".to_string(),
                "offline_access".to_string()
            ])
        );

        // Invalid: rejected, nothing changes
        assert!(matches!(
            set(Some("bad\"scope")).await,
            Err(OutboundOAuthError::Invalid(_))
        ));

        // Empty: removed (request the advertised scopes again)
        let SavedOutboundOAuthClient { summary, .. } = set(Some("")).await.unwrap();
        assert_eq!(summary.scopes, None);
    }

    #[tokio::test]
    async fn clearing_the_secret_resets_a_kept_auth_method_that_needs_one() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "srv",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;
        let set = |secret: Option<&str>, clear_client_secret: bool, method: Option<&str>| {
            set_preregistered_oauth_client(
                &runtime,
                space.id,
                "srv",
                SetOutboundOAuthClientInput {
                    client_id: "cid".to_string(),
                    client_secret: secret.map(|s| Zeroizing::new(s.to_string())),
                    clear_client_secret,
                    token_endpoint_auth_method: method.map(str::to_string),
                    redirect_host: None,
                    scopes: None,
                },
                OutboundOAuthRuntimeHandles::default(),
            )
        };
        let summary = || async {
            runtime
                .repositories
                .backend_oauth
                .get_summary(&space.id, "srv")
                .await
                .unwrap()
                .unwrap()
        };

        set(Some("  s3cret  "), false, Some("client_secret_post"))
            .await
            .expect("confidential client");
        let reg = runtime
            .repositories
            .backend_oauth
            .get(&space.id, "srv")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reg.client_secret.as_deref(),
            Some("s3cret"),
            "spaces around a pasted secret are dropped"
        );

        // `--clear-secret` alone switches to a public client
        set(None, true, None).await.expect("clear the secret");
        let s = summary().await;
        assert!(!s.has_client_secret);
        assert_eq!(s.token_endpoint_auth_method, None, "auto-detect");

        // `none`, then a secret without a method: auto-detect again
        set(None, false, Some("none")).await.unwrap();
        set(Some("again"), false, None).await.expect("add a secret");
        let s = summary().await;
        assert!(s.has_client_secret);
        assert_eq!(s.token_endpoint_auth_method, None);

        // An explicit contradiction is still rejected
        assert!(set(None, true, Some("client_secret_basic")).await.is_err());
    }

    #[tokio::test]
    async fn re_saving_the_same_client_keeps_the_sign_in() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "srv",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;
        let set = |secret: Option<&str>, redirect_host: Option<&str>, scopes: Option<&str>| {
            set_preregistered_oauth_client(
                &runtime,
                space.id,
                "srv",
                SetOutboundOAuthClientInput {
                    client_id: "cid".to_string(),
                    client_secret: secret.map(|s| Zeroizing::new(s.to_string())),
                    clear_client_secret: false,
                    token_endpoint_auth_method: None,
                    redirect_host: redirect_host.map(str::to_string),
                    scopes: scopes.map(str::to_string),
                },
                OutboundOAuthRuntimeHandles::default(),
            )
        };
        let sign_in = || async {
            mcpmux_core::CredentialRepository::save(
                runtime.repositories.credential.as_ref(),
                &mcpmux_core::Credential::access_token(space.id, "srv", "live", None),
            )
            .await
            .unwrap();
            RegistrationGuards::shared().connection_ticket(space.id, "srv")
        };
        let signed_in = || async {
            mcpmux_core::CredentialRepository::get(
                runtime.repositories.credential.as_ref(),
                &space.id,
                "srv",
                &mcpmux_core::CredentialType::AccessToken,
            )
            .await
            .unwrap()
            .is_some()
        };

        let saved = set(Some("s3cret"), None, None).await.unwrap();
        assert!(!saved.reauth_required, "there was no sign-in to clear");
        let connection = sign_in().await;

        // Saved again unchanged (the secret omitted or entered again), or with
        // only another redirect host: the tokens and the connection stay
        for saved in [
            set(None, None, None).await.unwrap(),
            set(Some("s3cret"), None, None).await.unwrap(),
            set(None, Some("127.0.0.1"), None).await.unwrap(),
        ] {
            assert!(!saved.reauth_required);
        }
        assert!(signed_in().await);
        assert!(connection.is_current());

        // The same client after the server moved to another origin: its tokens
        // must not be sent there
        let mut installed = runtime
            .repositories
            .installed_server
            .get_by_server_id(&space.id.to_string(), "srv")
            .await
            .unwrap()
            .unwrap();
        installed =
            installed.with_definition(&http_definition("srv", "https://moved.example.net/"));
        runtime
            .repositories
            .installed_server
            .update(&installed)
            .await
            .unwrap();
        set(None, None, None).await.unwrap();
        assert!(!signed_in().await, "signed out after the origin changed");
        assert!(!connection.is_current());
        let connection = sign_in().await;

        // Another secret or other scopes: a new sign-in
        assert!(
            set(Some("other"), None, None)
                .await
                .unwrap()
                .reauth_required
        );
        assert!(!signed_in().await);
        assert!(!connection.is_current());
        let connection = sign_in().await;
        set(None, None, Some("read")).await.unwrap();
        assert!(!signed_in().await);
        assert!(!connection.is_current());
    }

    #[tokio::test]
    async fn saving_again_after_a_failed_sign_out_finishes_it() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "srv",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;
        let set = |client_id: &str| {
            set_preregistered_oauth_client(
                &runtime,
                space.id,
                "srv",
                SetOutboundOAuthClientInput {
                    client_id: client_id.to_string(),
                    client_secret: None,
                    clear_client_secret: false,
                    token_endpoint_auth_method: None,
                    redirect_host: None,
                    scopes: None,
                },
                OutboundOAuthRuntimeHandles::default(),
            )
        };
        let sign_in = || async {
            mcpmux_core::CredentialRepository::save(
                runtime.repositories.credential.as_ref(),
                &mcpmux_core::Credential::access_token(space.id, "srv", "live", None),
            )
            .await
            .unwrap();
        };
        let signed_in = || async {
            mcpmux_core::CredentialRepository::get(
                runtime.repositories.credential.as_ref(),
                &space.id,
                "srv",
                &mcpmux_core::CredentialType::AccessToken,
            )
            .await
            .unwrap()
            .is_some()
        };
        // Deleting tokens fails while the trigger exists (like a database error)
        let database = &runtime.database;
        let fail_token_deletes = |fail: bool| async move {
            let sql = if fail {
                "CREATE TRIGGER keep_tokens BEFORE DELETE ON credentials \
                 BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END;"
            } else {
                "DROP TRIGGER keep_tokens;"
            };
            database
                .lock()
                .await
                .connection()
                .execute_batch(sql)
                .unwrap();
        };

        set("old").await.unwrap();
        sign_in().await;

        // The new client is saved, but its sign-out of the old one fails
        fail_token_deletes(true).await;
        let err = set("new").await.expect_err("the sign-out fails");
        assert!(matches!(err, OutboundOAuthError::Incomplete(_)), "{err}");
        assert!(
            signed_in().await,
            "the old client's tokens are still stored"
        );
        let saved = runtime
            .repositories
            .backend_oauth
            .get_summary(&space.id, "srv")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.client_id, "new");

        // Saving the same client again finishes the sign-out
        fail_token_deletes(false).await;
        let saved = set("new").await.expect("the sign-out finishes");
        assert!(!signed_in().await, "the old client's tokens are cleared");
        assert!(saved.reauth_required);

        // Once it has, an unchanged save keeps the new client's sign-in
        sign_in().await;
        let saved = set("new").await.unwrap();
        assert!(signed_in().await);
        assert!(!saved.reauth_required);
    }

    #[tokio::test]
    async fn set_probes_callback_ports_without_holding_the_server_lock() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "srv",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;
        // Every candidate port is taken: resolving the port waits for a
        // stopping gateway to release one before it picks another
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _hold_default =
            std::net::TcpListener::bind(("127.0.0.1", branding::DEFAULT_OAUTH_CALLBACK_PORT)).ok();
        runtime
            .repositories
            .app_settings
            .set(
                "oauth.callback_port",
                &held.local_addr().unwrap().port().to_string(),
            )
            .await
            .unwrap();

        let set = {
            let runtime = runtime.clone();
            tokio::spawn(async move {
                set_preregistered_oauth_client(
                    &runtime,
                    space.id,
                    "srv",
                    SetOutboundOAuthClientInput {
                        client_id: "cid".to_string(),
                        client_secret: None,
                        clear_client_secret: false,
                        token_endpoint_auth_method: None,
                        redirect_host: None,
                        scopes: None,
                    },
                    OutboundOAuthRuntimeHandles::default(),
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Meanwhile the server's lock stays free: its token saves aren't held up
        let lock = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            RegistrationGuards::shared().lock(space.id, "srv"),
        )
        .await
        .expect("the server's lock is not held while callback ports are probed");
        drop(lock);
        set.await.unwrap().expect("set");
    }

    #[tokio::test]
    async fn a_rejected_set_leaves_connections_and_sign_ins_current() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "srv",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;
        let connection = RegistrationGuards::shared().connection_ticket(space.id, "srv");
        let sign_in = RegistrationGuards::shared().ticket(space.id, "srv");

        // Rejected after the current client is read (under the server's lock)
        let err = set_preregistered_oauth_client(
            &runtime,
            space.id,
            "srv",
            SetOutboundOAuthClientInput {
                client_id: "cid".to_string(),
                client_secret: None,
                clear_client_secret: false,
                token_endpoint_auth_method: Some("client_secret_post".to_string()),
                redirect_host: None,
                scopes: None,
            },
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect_err("client_secret_post needs a secret");
        assert!(matches!(err, OutboundOAuthError::Invalid(_)), "{err}");
        assert!(
            connection.is_current(),
            "a live connection still saves refreshed tokens"
        );
        assert!(sign_in.is_current(), "a sign-in in progress continues");

        // A Set that saves supersedes both
        set_preregistered_oauth_client(
            &runtime,
            space.id,
            "srv",
            SetOutboundOAuthClientInput {
                client_id: "cid".to_string(),
                client_secret: None,
                clear_client_secret: false,
                token_endpoint_auth_method: None,
                redirect_host: None,
                scopes: None,
            },
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect("set");
        assert!(!connection.is_current());
        assert!(!sign_in.is_current());
    }

    #[tokio::test]
    async fn clear_waits_for_a_set_in_progress_and_clears_what_it_saved() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "srv",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;

        // A Set holds the lock and hasn't written yet when Clear arrives
        let set_lock = RegistrationGuards::shared()
            .lock_registration(space.id, "srv")
            .await;
        let clear = {
            let runtime = runtime.clone();
            tokio::spawn(async move {
                clear_preregistered_oauth_client(
                    &runtime,
                    space.id,
                    "srv",
                    OutboundOAuthRuntimeHandles::default(),
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!clear.is_finished(), "Clear waits for the Set");
        OutboundOAuthRepository::save(
            runtime.repositories.backend_oauth.as_ref(),
            &OutboundOAuthRegistration::new(
                space.id,
                "srv",
                "https://mcp.example.com/",
                "custom",
                "http://localhost:45819/oauth2redirect",
            )
            .with_user_configured(true),
        )
        .await
        .unwrap();
        drop(set_lock);

        clear.await.unwrap().expect("clear");
        assert!(runtime
            .repositories
            .backend_oauth
            .get_summary(&space.id, "srv")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn clear_without_a_custom_client_keeps_the_automatic_client_and_tokens() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "auto",
            "https://mcp.example.com/",
            true,
            None,
        )
        .await;
        OutboundOAuthRepository::save(
            runtime.repositories.backend_oauth.as_ref(),
            &OutboundOAuthRegistration::new(
                space.id,
                "auto",
                "https://mcp.example.com/",
                "dcr-client",
                "http://127.0.0.1:45819/oauth2redirect",
            ),
        )
        .await
        .unwrap();
        mcpmux_core::CredentialRepository::save(
            runtime.repositories.credential.as_ref(),
            &mcpmux_core::Credential::access_token(space.id, "auto", "live-token", None),
        )
        .await
        .unwrap();

        clear_preregistered_oauth_client(
            &runtime,
            space.id,
            "auto",
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect("clearing without a custom client is a no-op");

        let reg = runtime
            .repositories
            .backend_oauth
            .get(&space.id, "auto")
            .await
            .unwrap()
            .expect("the automatic client stays");
        assert_eq!(reg.client_id, "dcr-client");
        assert!(mcpmux_core::CredentialRepository::get(
            runtime.repositories.credential.as_ref(),
            &space.id,
            "auto",
            &mcpmux_core::CredentialType::AccessToken,
        )
        .await
        .unwrap()
        .is_some());
    }

    #[tokio::test]
    async fn clear_is_not_blocked_by_an_unreadable_credential_profile() {
        let (_dir, runtime, space) = test_runtime().await;

        // A linked profile encrypted under another master key (e.g. after a key reset)
        let mut values = HashMap::new();
        values.insert("TENANT".to_string(), "acme".to_string());
        let profile = CredentialProfile::new("Acme", "locked-profile", values);
        let wrong_key = Arc::new(FieldEncryptor::new(&generate_master_key().unwrap()).unwrap());
        SqliteCredentialProfileRepository::new(runtime.database.clone(), wrong_key)
            .save(&profile)
            .await
            .unwrap();
        assert!(runtime
            .repositories
            .credential_profile
            .get(&profile.id)
            .await
            .is_err());

        install_http_server(
            &runtime,
            &space,
            "locked-profile",
            "https://${input:TENANT}.example.com/mcp",
            true,
            Some(profile.id),
        )
        .await;
        OutboundOAuthRepository::save(
            runtime.repositories.backend_oauth.as_ref(),
            &OutboundOAuthRegistration::new(
                space.id,
                "locked-profile",
                "https://acme.example.com/mcp",
                "cid",
                "http://localhost:45819/oauth2redirect",
            )
            .with_user_configured(true),
        )
        .await
        .unwrap();

        clear_preregistered_oauth_client(
            &runtime,
            space.id,
            "locked-profile",
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect("an unreadable credential profile must not block clearing the OAuth client");
        assert!(runtime
            .repositories
            .backend_oauth
            .get_summary(&space.id, "locked-profile")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn clear_rejects_stdio_servers() {
        let (_dir, runtime, space) = test_runtime().await;
        let def = ServerDefinition {
            id: "stdio-server".to_string(),
            name: "stdio-server".to_string(),
            description: None,
            alias: None,
            icon: None,
            categories: vec![],
            transport: TransportConfig::Stdio {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                metadata: TransportMetadata::default(),
            },
            auth: None,
            installation: None,
            publisher: None,
            source: ServerSource::default(),
            badges: vec![],
            hosting_type: HostingType::default(),
            license: None,
            license_url: None,
            capabilities: None,
            sponsored: None,
            media: None,
            changelog_url: None,
        };
        let installed =
            InstalledServer::new(space.id.to_string(), "stdio-server").with_definition(&def);
        runtime
            .repositories
            .installed_server
            .install(&installed)
            .await
            .unwrap();

        let err = clear_preregistered_oauth_client(
            &runtime,
            space.id,
            "stdio-server",
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .expect_err("stdio servers have no OAuth client to clear");
        assert!(matches!(err, OutboundOAuthError::Invalid(_)));
    }

    #[tokio::test]
    async fn set_and_clear_work_on_disabled_server_and_clear_tokens_and_emit_event() {
        let (_dir, runtime, space) = test_runtime().await;
        install_http_server(
            &runtime,
            &space,
            "disabled-http",
            "https://mcp.hubspot.com/",
            false,
            None,
        )
        .await;

        runtime
            .repositories
            .credential
            .save(&mcpmux_core::Credential::access_token(
                space.id,
                "disabled-http",
                "stale-tok",
                None,
            ))
            .await
            .unwrap();

        let mut events = runtime.subscribe_events();
        set_preregistered_oauth_client(
            &runtime,
            space.id,
            "disabled-http",
            SetOutboundOAuthClientInput {
                client_id: "cid".to_string(),
                client_secret: None,
                clear_client_secret: false,
                token_endpoint_auth_method: None,
                redirect_host: None,
                scopes: None,
            },
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .unwrap();

        assert!(runtime
            .repositories
            .credential
            .get(
                &space.id,
                "disabled-http",
                &mcpmux_core::CredentialType::AccessToken,
            )
            .await
            .unwrap()
            .is_none());

        // The callers announce the change on the gateway channel (bridged to
        // this bus), so the helper itself emits nothing: no duplicate.
        assert!(events.try_recv().is_none());

        clear_preregistered_oauth_client(
            &runtime,
            space.id,
            "disabled-http",
            OutboundOAuthRuntimeHandles::default(),
        )
        .await
        .unwrap();

        assert!(events.try_recv().is_none());
    }
}
