//! Database-backed CredentialStore adapter for rmcp SDK integration.
//!
//! Bridges our typed credential rows (CredentialRepository) and
//! client registrations (OutboundOAuthRepository) to rmcp's unified
//! CredentialStore interface.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use mcpmux_core::{
    Credential, CredentialRepository, CredentialType, OutboundOAuthRegistration,
    OutboundOAuthRepository,
};
use oauth2::{basic::BasicTokenType, AccessToken, RefreshToken, TokenResponse};
use rmcp::transport::auth::{AuthError, CredentialStore, OAuthTokenResponse, StoredCredentials};
use tracing::{debug, warn};
use uuid::Uuid;

use super::registration_guard::{FlowTicket, RegistrationGuards};

/// Database-backed credential store for rmcp OAuth integration.
///
/// This adapter bridges our encrypted database storage to rmcp's CredentialStore trait,
/// allowing the SDK to handle token refresh automatically while we maintain persistent storage.
///
/// IMPORTANT: This store does NOT cache credentials to ensure that expires_in is always
/// recalculated on each load(). RMCP calls load() before each request to check token expiry,
/// so we must return fresh expiration data for automatic token refresh to work correctly.
pub struct DatabaseCredentialStore {
    space_id: Uuid,
    server_id: String,
    server_url: String,
    credential_repo: Arc<dyn CredentialRepository>,
    backend_oauth_repo: Arc<dyn OutboundOAuthRepository>,
    /// The server's generations when this store was created (or its sign-in
    /// started). Writes are refused once the server's client or credentials
    /// changed since: the client saved or cleared, a logout, a disconnect that
    /// clears tokens, removal. Those also drop the connection that owns this
    /// store, so a refresh still in flight can't put back what they deleted.
    /// A disconnect or disable that keeps the tokens doesn't stop a refresh
    /// from storing its rotated tokens. A sign-in's store (see
    /// [`Self::with_flow_ticket`]) is also stopped by any cancel.
    ticket: FlowTicket,
}

impl DatabaseCredentialStore {
    pub fn new(
        space_id: Uuid,
        server_id: impl Into<String>,
        server_url: impl Into<String>,
        credential_repo: Arc<dyn CredentialRepository>,
        backend_oauth_repo: Arc<dyn OutboundOAuthRepository>,
    ) -> Self {
        let server_id = server_id.into();
        Self {
            ticket: RegistrationGuards::shared().connection_ticket(space_id, &server_id),
            space_id,
            server_id,
            server_url: server_url.into(),
            credential_repo,
            backend_oauth_repo,
        }
    }

    /// Tie this store to one sign-in, so a code exchange that finishes after
    /// the sign-in was cancelled (e.g. the user saved or cleared the server's
    /// OAuth client meanwhile) stores neither tokens nor a registration.
    pub fn with_flow_ticket(mut self, ticket: FlowTicket) -> Self {
        self.ticket = ticket;
        self
    }

    /// Build an OAuthTokenResponse from separate access_token and refresh_token credentials.
    fn build_token_response(
        access_cred: &Credential,
        refresh_cred: Option<&Credential>,
    ) -> OAuthTokenResponse {
        // Recalculate expires_in from stored expires_at
        let expires_in = access_cred.expires_at.map(|exp| {
            let duration = exp - Utc::now();
            std::time::Duration::from_secs(duration.num_seconds().max(0) as u64)
        });

        build_token_response(
            access_cred.value.clone(),
            refresh_cred.map(|r| r.value.clone()),
            expires_in,
        )
    }

    /// Save SDK's StoredCredentials to our typed credential rows.
    async fn save_to_database(&self, creds: &StoredCredentials) -> Result<(), AuthError> {
        // Every write runs under the server's registration lock, which changes
        // of its client or credentials hold too, and only while nothing has
        // changed them since this store was created (see `ticket`).
        let _registration_lock = self.ticket.lock_for_write().await.map_err(|e| {
            warn!(
                "[CredentialStore] Not saving OAuth credentials for {}/{}: {}",
                self.space_id, self.server_id, e
            );
            AuthError::InternalError(format!("Not saving OAuth credentials: {e}"))
        })?;

        // Inspect the stored registration via zero-decryption summary BEFORE
        // persisting tokens or registration. If an in-flight OAuth exchange or
        // token refresh finishes after the user saved or replaced the server's
        // client registration (especially a user-configured pre-registered
        // client), refuse the stale write instead of clobbering the newer row
        // or writing tokens for the wrong client_id.
        let existing_summary = self
            .backend_oauth_repo
            .get_summary(&self.space_id, &self.server_id)
            .await
            .map_err(|e| {
                AuthError::InternalError(format!(
                    "Failed to inspect stored OAuth client registration: {}",
                    e
                ))
            })?;

        // A current sign-in may replace an automatic (DCR/CIMD) client stored
        // earlier, e.g. when saving the client it just registered failed. A
        // refresh by an older connection may not: a newer sign-in stored the
        // row. A user-configured client is never replaced here.
        let replace_registration = existing_summary.as_ref().is_some_and(|summary| {
            !creds.client_id.is_empty()
                && summary.client_id != creds.client_id
                && !summary.user_configured
                && self.ticket.is_sign_in()
        });
        if !creds.client_id.is_empty() && !replace_registration {
            if let Some(ref summary) = existing_summary {
                if summary.client_id != creds.client_id {
                    warn!(
                        "[CredentialStore] Refusing stale OAuth credential save for {}/{}: \
                         in-flight client_id={} does not match stored client_id={} (user_configured={})",
                        self.space_id,
                        self.server_id,
                        creds.client_id,
                        summary.client_id,
                        summary.user_configured
                    );
                    return Err(AuthError::InternalError(
                        "OAuth client registration changed while sign-in or refresh was in progress"
                            .to_string(),
                    ));
                }
            }
        }

        // Only a sign-in creates a registration. A refresh by a connection whose
        // client is no longer stored (the server rejected it and it was
        // dropped) must not bring it and its tokens back.
        if !creds.client_id.is_empty() && existing_summary.is_none() && !self.ticket.is_sign_in() {
            warn!(
                "[CredentialStore] Not saving OAuth credentials for {}/{}: \
                 client {} is no longer stored",
                self.space_id, self.server_id, creds.client_id
            );
            return Err(AuthError::InternalError(
                "The OAuth client was removed while a refresh was in progress".to_string(),
            ));
        }

        // Save tokens as separate rows
        if let Some(token_response) = &creds.token_response {
            let access_token_str = token_response.access_token().secret().to_string();
            let expires_at = token_response
                .expires_in()
                .map(|d| Utc::now() + Duration::seconds(d.as_secs() as i64));

            // Save access_token row
            let access_cred = Credential::access_token(
                self.space_id,
                &self.server_id,
                access_token_str,
                expires_at,
            );
            self.credential_repo.save(&access_cred).await.map_err(|e| {
                AuthError::InternalError(format!("Failed to save access token: {}", e))
            })?;

            // Save refresh_token row (if present in response).
            // If the response doesn't include a refresh_token, preserve the existing one
            // in the database — some providers (e.g. Atlassian) omit it during token rotation.
            if let Some(refresh_token) = token_response.refresh_token() {
                let refresh_cred = Credential::refresh_token(
                    self.space_id,
                    &self.server_id,
                    refresh_token.secret().to_string(),
                    None, // Refresh tokens typically don't have a fixed expiry
                );
                self.credential_repo
                    .save(&refresh_cred)
                    .await
                    .map_err(|e| {
                        AuthError::InternalError(format!("Failed to save refresh token: {}", e))
                    })?;
            }
            // If no refresh_token in response, existing refresh_token row stays untouched

            debug!(
                "[CredentialStore] Saved tokens for {}/{}",
                self.space_id, self.server_id
            );
        }

        // Save a bare client registration when none exists yet, or when this
        // sign-in replaces an automatic one (keeping its redirect URI). A full
        // registration already stored for this client_id matched above.
        if !creds.client_id.is_empty() && (existing_summary.is_none() || replace_registration) {
            let redirect_uri = if replace_registration {
                self.backend_oauth_repo
                    .get(&self.space_id, &self.server_id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|reg| reg.redirect_uri.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let registration = OutboundOAuthRegistration::new(
                self.space_id,
                &self.server_id,
                &self.server_url,
                &creds.client_id,
                redirect_uri,
            );

            self.backend_oauth_repo
                .save(&registration)
                .await
                .map_err(|e| {
                    AuthError::InternalError(format!("Failed to save registration: {}", e))
                })?;

            debug!(
                "[CredentialStore] Saved client registration for {}/{}",
                self.space_id, self.server_id
            );
        }

        Ok(())
    }
}

/// Proactive refresh window matching rmcp's `REFRESH_BUFFER_SECS` (30s).
///
/// `build_token_response` populates `expires_in` with the *remaining* lifetime
/// rather than the token's original lifetime. rmcp 3.12+ uses a proactive
/// buffer of `min(30, expires_in / 2)` so short-lived tokens aren't refreshed
/// immediately; without accounting for that here, a 1-hour token with 5s left
/// looks like a brand-new 5s token (2s buffer) and won't refresh proactively.
const PROACTIVE_REFRESH_WINDOW_SECS: u64 = 30;

/// Compute the `token_received_at` timestamp to pair with a recalculated
/// `expires_in` so rmcp proactively refreshes once remaining time enters
/// [`PROACTIVE_REFRESH_WINDOW_SECS`].
fn effective_token_received_at(expires_in: Option<std::time::Duration>) -> u64 {
    let now = now_epoch_secs();
    match expires_in {
        Some(rem) if rem.as_secs() < PROACTIVE_REFRESH_WINDOW_SECS => {
            now.saturating_sub(rem.as_secs())
        }
        _ => now,
    }
}

/// Current time as seconds since UNIX epoch, matching rmcp's `AuthorizationManager::now_epoch_secs()`.
///
/// Used when loading credentials from the database: since `build_token_response` recalculates
/// `expires_in` as remaining time from the stored `expires_at`, setting `token_received_at = now`
/// makes rmcp's expiry arithmetic correct (`remaining = expires_in - (now - received_at)` = `expires_in`),
/// enabling proactive token refresh before expiry instead of waiting for a 401.
fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl CredentialStore for DatabaseCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        debug!(
            "[CredentialStore] load() called for {}/{}",
            self.space_id, self.server_id
        );

        // Load from database — no caching, expires_in recalculated each time.
        // rmcp only takes the client_id from here, so don't read the client secret.
        let client_id = self
            .backend_oauth_repo
            .get_client_id(&self.space_id, &self.server_id)
            .await
            .map_err(|e| AuthError::InternalError(format!("Failed to load registration: {}", e)))?;

        // Load access_token and refresh_token as separate rows
        let access_cred = self
            .credential_repo
            .get(
                &self.space_id,
                &self.server_id,
                &CredentialType::AccessToken,
            )
            .await
            .map_err(|e| AuthError::InternalError(format!("Failed to load access token: {}", e)))?;

        let refresh_cred = self
            .credential_repo
            .get(
                &self.space_id,
                &self.server_id,
                &CredentialType::RefreshToken,
            )
            .await
            .map_err(|e| {
                AuthError::InternalError(format!("Failed to load refresh token: {}", e))
            })?;

        let stored = match (client_id, access_cred.as_ref()) {
            (Some(client_id), Some(access)) => {
                debug!(
                    "[CredentialStore] Loaded registration + token for {}/{}, client_id={}",
                    self.space_id, self.server_id, client_id
                );
                let token_response = Self::build_token_response(access, refresh_cred.as_ref());
                let received_at = effective_token_received_at(token_response.expires_in());
                Some(StoredCredentials::new(
                    client_id,
                    Some(token_response),
                    Vec::new(),
                    Some(received_at),
                ))
            }
            (Some(client_id), None) => {
                debug!(
                    "[CredentialStore] Loaded registration (no token) for {}/{}, client_id={} - will reuse for DCR",
                    self.space_id, self.server_id, client_id
                );
                Some(StoredCredentials::new(
                    client_id,
                    None,
                    Vec::new(),
                    Some(now_epoch_secs()),
                ))
            }
            (None, Some(access)) => {
                warn!(
                    "[CredentialStore] Token without registration for {}/{}",
                    self.space_id, self.server_id
                );
                let token_response = Self::build_token_response(access, refresh_cred.as_ref());
                let received_at = effective_token_received_at(token_response.expires_in());
                Some(StoredCredentials::new(
                    String::new(),
                    Some(token_response),
                    Vec::new(),
                    Some(received_at),
                ))
            }
            (None, None) => {
                debug!(
                    "[CredentialStore] No registration or token for {}/{} - will do fresh DCR",
                    self.space_id, self.server_id
                );
                None
            }
        };

        Ok(stored)
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.save_to_database(&credentials).await
    }

    async fn clear(&self) -> Result<(), AuthError> {
        // A superseded store must not clear tokens stored since.
        let Ok(_registration_lock) = self.ticket.lock_for_write().await else {
            return Ok(());
        };
        self.credential_repo
            .clear_tokens(&self.space_id, &self.server_id)
            .await
            .map_err(|e| AuthError::InternalError(format!("Failed to clear tokens: {}", e)))?;

        debug!(
            "[CredentialStore] Cleared tokens for {}/{}",
            self.space_id, self.server_id
        );
        Ok(())
    }
}

/// Build an OAuthTokenResponse from components.
fn build_token_response(
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<std::time::Duration>,
) -> OAuthTokenResponse {
    use oauth2::StandardTokenResponse;
    use rmcp::transport::auth::VendorExtraTokenFields;

    let mut response = StandardTokenResponse::new(
        AccessToken::new(access_token),
        BasicTokenType::Bearer,
        VendorExtraTokenFields::default(),
    );

    if let Some(refresh) = refresh_token {
        response.set_refresh_token(Some(RefreshToken::new(refresh)));
    }

    if let Some(expires) = expires_in {
        response.set_expires_in(Some(&expires));
    }

    response
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;

    // Mock implementations for testing
    #[derive(Clone)]
    struct MockCredentialRepo {
        credentials: Arc<tokio::sync::RwLock<Vec<Credential>>>,
    }

    impl MockCredentialRepo {
        fn new() -> Self {
            Self {
                credentials: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl CredentialRepository for MockCredentialRepo {
        async fn get(
            &self,
            space_id: &Uuid,
            server_id: &str,
            credential_type: &CredentialType,
        ) -> anyhow::Result<Option<Credential>> {
            let creds = self.credentials.read().await;
            Ok(creds
                .iter()
                .find(|c| {
                    c.space_id == *space_id
                        && c.server_id == server_id
                        && c.credential_type == *credential_type
                })
                .cloned())
        }

        async fn get_all(
            &self,
            space_id: &Uuid,
            server_id: &str,
        ) -> anyhow::Result<Vec<Credential>> {
            let creds = self.credentials.read().await;
            Ok(creds
                .iter()
                .filter(|c| c.space_id == *space_id && c.server_id == server_id)
                .cloned()
                .collect())
        }

        async fn save(&self, credential: &Credential) -> anyhow::Result<()> {
            let mut creds = self.credentials.write().await;
            // Upsert: remove existing with same key, then insert
            creds.retain(|c| {
                !(c.space_id == credential.space_id
                    && c.server_id == credential.server_id
                    && c.credential_type == credential.credential_type)
            });
            creds.push(credential.clone());
            Ok(())
        }

        async fn delete(
            &self,
            space_id: &Uuid,
            server_id: &str,
            credential_type: &CredentialType,
        ) -> anyhow::Result<()> {
            let mut creds = self.credentials.write().await;
            creds.retain(|c| {
                !(c.space_id == *space_id
                    && c.server_id == server_id
                    && c.credential_type == *credential_type)
            });
            Ok(())
        }

        async fn delete_all(&self, space_id: &Uuid, server_id: &str) -> anyhow::Result<()> {
            let mut creds = self.credentials.write().await;
            creds.retain(|c| !(c.space_id == *space_id && c.server_id == server_id));
            Ok(())
        }

        async fn clear_tokens(&self, space_id: &Uuid, server_id: &str) -> anyhow::Result<bool> {
            let mut creds = self.credentials.write().await;
            let before = creds.len();
            creds.retain(|c| {
                !(c.space_id == *space_id
                    && c.server_id == server_id
                    && c.credential_type.is_oauth())
            });
            Ok(creds.len() < before)
        }

        async fn list_for_space(&self, space_id: &Uuid) -> anyhow::Result<Vec<Credential>> {
            let creds = self.credentials.read().await;
            Ok(creds
                .iter()
                .filter(|c| c.space_id == *space_id)
                .cloned()
                .collect())
        }
    }

    #[derive(Clone)]
    pub(crate) struct MockOAuthRepo {
        registration: Arc<tokio::sync::RwLock<Option<OutboundOAuthRegistration>>>,
    }

    impl MockOAuthRepo {
        pub(crate) fn new() -> Self {
            Self {
                registration: Arc::new(tokio::sync::RwLock::new(None)),
            }
        }

        async fn set(&self, reg: OutboundOAuthRegistration) {
            *self.registration.write().await = Some(reg);
        }
    }

    #[async_trait]
    impl OutboundOAuthRepository for MockOAuthRepo {
        async fn get(
            &self,
            _space_id: &Uuid,
            _server_id: &str,
        ) -> anyhow::Result<Option<OutboundOAuthRegistration>> {
            Ok(self.registration.read().await.clone())
        }

        async fn save(&self, registration: &OutboundOAuthRegistration) -> anyhow::Result<()> {
            *self.registration.write().await = Some(registration.clone());
            Ok(())
        }

        async fn delete(&self, _space_id: &Uuid, _server_id: &str) -> anyhow::Result<()> {
            *self.registration.write().await = None;
            Ok(())
        }

        async fn list_for_space(
            &self,
            _space_id: &Uuid,
        ) -> anyhow::Result<Vec<OutboundOAuthRegistration>> {
            Ok(vec![])
        }
    }

    #[test]
    fn test_build_token_response() {
        let response = build_token_response(
            "access123".to_string(),
            Some("refresh456".to_string()),
            Some(std::time::Duration::from_secs(3600)),
        );

        assert_eq!(response.access_token().secret(), "access123");
        assert_eq!(
            response.refresh_token().map(|t| t.secret().as_str()),
            Some("refresh456")
        );
    }

    /// A registration whose full read fails, e.g. because its client secret no
    /// longer decrypts. Only `get_client_id` works.
    struct UnreadableSecretRepo;

    #[async_trait]
    impl OutboundOAuthRepository for UnreadableSecretRepo {
        async fn get(
            &self,
            _space_id: &Uuid,
            _server_id: &str,
        ) -> anyhow::Result<Option<OutboundOAuthRegistration>> {
            anyhow::bail!("Failed to decrypt OAuth client secret")
        }

        async fn get_client_id(
            &self,
            _space_id: &Uuid,
            _server_id: &str,
        ) -> anyhow::Result<Option<String>> {
            Ok(Some("test-client-id".to_string()))
        }

        async fn save(&self, _registration: &OutboundOAuthRegistration) -> anyhow::Result<()> {
            Ok(())
        }

        async fn delete(&self, _space_id: &Uuid, _server_id: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn list_for_space(
            &self,
            _space_id: &Uuid,
        ) -> anyhow::Result<Vec<OutboundOAuthRegistration>> {
            Ok(vec![])
        }
    }

    /// rmcp loads credentials before every request but takes only the client_id,
    /// so the load mustn't read (and decrypt) the client secret
    #[tokio::test]
    async fn test_load_reads_only_the_client_id() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";

        let cred_repo = Arc::new(MockCredentialRepo::new());
        let access_cred = Credential::access_token(
            space_id,
            server_id,
            "token123",
            Some(Utc::now() + Duration::hours(1)),
        );
        cred_repo.save(&access_cred).await.unwrap();

        let store = DatabaseCredentialStore::new(
            space_id,
            server_id,
            "https://test.example.com",
            cred_repo,
            Arc::new(UnreadableSecretRepo),
        );

        let stored = store.load().await.unwrap().expect("credentials load");
        assert_eq!(stored.client_id, "test-client-id");
        assert!(stored.token_response.is_some());
    }

    #[tokio::test]
    async fn test_expires_in_recalculated_on_each_load() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let server_url = "https://test.example.com";

        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());

        // Set up a registration
        let registration = OutboundOAuthRegistration::new(
            space_id,
            server_id,
            server_url,
            "test-client-id",
            "http://localhost:3000/callback".to_string(),
        );
        oauth_repo.set(registration).await;

        // Set up access_token that expires in 10 seconds
        let access_cred = Credential::access_token(
            space_id,
            server_id,
            "token123",
            Some(Utc::now() + Duration::seconds(10)),
        );
        let refresh_cred = Credential::refresh_token(space_id, server_id, "refresh123", None);

        cred_repo.save(&access_cred).await.unwrap();
        cred_repo.save(&refresh_cred).await.unwrap();

        let store =
            DatabaseCredentialStore::new(space_id, server_id, server_url, cred_repo, oauth_repo);

        // First load - should have ~10 seconds
        let stored1 = store.load().await.unwrap().unwrap();
        let token1 = stored1.token_response.as_ref().unwrap();
        let expires_in_1 = token1.expires_in().unwrap();
        assert!(expires_in_1.as_secs() >= 9 && expires_in_1.as_secs() <= 10);

        // Wait 2 seconds
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

        // Second load - should have ~8 seconds (recalculated, not cached)
        let stored2 = store.load().await.unwrap().unwrap();
        let token2 = stored2.token_response.as_ref().unwrap();
        let expires_in_2 = token2.expires_in().unwrap();

        assert!(
            expires_in_2.as_secs() >= 7 && expires_in_2.as_secs() <= 8,
            "Expected expires_in to decrease from ~10s to ~8s, but got {} seconds",
            expires_in_2.as_secs()
        );

        assert!(
            expires_in_2 < expires_in_1,
            "expires_in should decrease on subsequent loads (was {}, now {})",
            expires_in_1.as_secs(),
            expires_in_2.as_secs()
        );
    }

    #[tokio::test]
    async fn test_expired_token_detected() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let server_url = "https://test.example.com";

        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());

        let registration = OutboundOAuthRegistration::new(
            space_id,
            server_id,
            server_url,
            "test-client-id",
            "http://localhost:3000/callback".to_string(),
        );
        oauth_repo.set(registration).await;

        // Set up access_token that already expired (5 seconds ago)
        let access_cred = Credential::access_token(
            space_id,
            server_id,
            "expired_token",
            Some(Utc::now() - Duration::seconds(5)),
        );
        let refresh_cred = Credential::refresh_token(space_id, server_id, "refresh123", None);

        cred_repo.save(&access_cred).await.unwrap();
        cred_repo.save(&refresh_cred).await.unwrap();

        let store =
            DatabaseCredentialStore::new(space_id, server_id, server_url, cred_repo, oauth_repo);

        let stored = store.load().await.unwrap().unwrap();
        let token = stored.token_response.as_ref().unwrap();
        let expires_in = token.expires_in().unwrap();

        assert_eq!(
            expires_in.as_secs(),
            0,
            "Expired token should have expires_in = 0, got {} seconds",
            expires_in.as_secs()
        );
    }

    #[tokio::test]
    async fn test_save_updates_database() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let server_url = "https://test.example.com";

        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());

        // A sign-in's first save creates the registration
        let store = DatabaseCredentialStore::new(
            space_id,
            server_id,
            server_url,
            Arc::clone(&cred_repo) as Arc<dyn CredentialRepository>,
            Arc::clone(&oauth_repo) as Arc<dyn OutboundOAuthRepository>,
        )
        .with_flow_ticket(RegistrationGuards::shared().ticket(space_id, server_id));

        // Save new credentials
        let token_response = build_token_response(
            "new_token".to_string(),
            Some("new_refresh".to_string()),
            Some(std::time::Duration::from_secs(3600)),
        );

        let credentials = StoredCredentials::new(
            "new-client-id".to_string(),
            Some(token_response),
            Vec::new(),
            None,
        );

        store.save(credentials).await.unwrap();

        // Verify access_token row
        let saved_access = cred_repo
            .get(&space_id, server_id, &CredentialType::AccessToken)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_access.value, "new_token");

        // Verify refresh_token row
        let saved_refresh = cred_repo
            .get(&space_id, server_id, &CredentialType::RefreshToken)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_refresh.value, "new_refresh");

        // Verify registration
        let saved_reg = oauth_repo.get(&space_id, server_id).await.unwrap().unwrap();
        assert_eq!(saved_reg.client_id, "new-client-id");
    }

    /// A refresh by a connection made before the server's client or credentials
    /// changed (client saved or cleared, logout, disconnect, removal) can't
    /// save: its tokens would belong to the old client, or come back after a
    /// logout. A store created after the change saves normally.
    #[tokio::test]
    async fn test_save_refused_after_a_registration_change_since_creation() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let server_url = "https://test.example.com";

        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());
        let store = |cred_repo: &Arc<MockCredentialRepo>, oauth_repo: &Arc<MockOAuthRepo>| {
            DatabaseCredentialStore::new(
                space_id,
                server_id,
                server_url,
                Arc::clone(cred_repo) as Arc<dyn CredentialRepository>,
                Arc::clone(oauth_repo) as Arc<dyn OutboundOAuthRepository>,
            )
        };
        let credentials = || {
            StoredCredentials::new(
                "client-a".to_string(),
                Some(build_token_response(
                    "refreshed".to_string(),
                    Some("rotated".to_string()),
                    Some(std::time::Duration::from_secs(3600)),
                )),
                Vec::new(),
                None,
            )
        };

        let old_connection = store(&cred_repo, &oauth_repo);
        // e.g. a logout: lock, cancel, delete, release
        drop(
            RegistrationGuards::shared()
                .lock_registration(space_id, server_id)
                .await,
        );

        assert!(old_connection.save(credentials()).await.is_err());
        assert!(cred_repo
            .get(&space_id, server_id, &CredentialType::AccessToken)
            .await
            .unwrap()
            .is_none());
        assert!(oauth_repo
            .get(&space_id, server_id)
            .await
            .unwrap()
            .is_none());
        // Its clear is a no-op too
        old_connection.clear().await.unwrap();

        store(&cred_repo, &oauth_repo)
            .with_flow_ticket(RegistrationGuards::shared().ticket(space_id, server_id))
            .save(credentials())
            .await
            .expect("a sign-in started after the change saves");
        assert!(cred_repo
            .get(&space_id, server_id, &CredentialType::AccessToken)
            .await
            .unwrap()
            .is_some());
    }

    /// A sign-in whose own registration save failed finds an older automatic
    /// client stored: its tokens and client replace it (keeping the redirect
    /// URI). A refresh by an older connection never replaces a newer client,
    /// and nothing here replaces a user-configured one.
    #[tokio::test]
    async fn test_a_current_sign_in_replaces_an_older_automatic_client() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let redirect = "http://127.0.0.1:45819/oauth2redirect";
        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());
        let store = || {
            DatabaseCredentialStore::new(
                space_id,
                server_id,
                "https://test.example.com",
                Arc::clone(&cred_repo) as Arc<dyn CredentialRepository>,
                Arc::clone(&oauth_repo) as Arc<dyn OutboundOAuthRepository>,
            )
        };
        let credentials = |client_id: &str| {
            StoredCredentials::new(
                client_id.to_string(),
                Some(build_token_response(
                    "access".to_string(),
                    Some("refresh".to_string()),
                    Some(std::time::Duration::from_secs(3600)),
                )),
                Vec::new(),
                None,
            )
        };
        let stored = |client: &str, user_configured: bool| {
            OutboundOAuthRegistration::new(
                space_id,
                server_id,
                "https://test.example.com",
                client,
                redirect,
            )
            .with_user_configured(user_configured)
        };
        let sign_in =
            || store().with_flow_ticket(RegistrationGuards::shared().ticket(space_id, server_id));

        oauth_repo.save(&stored("dcr-old", false)).await.unwrap();
        assert!(
            store().save(credentials("dcr-new")).await.is_err(),
            "a connection's refresh never replaces the stored client"
        );
        sign_in()
            .save(credentials("dcr-new"))
            .await
            .expect("a current sign-in replaces an older automatic client");
        let reg = oauth_repo.get(&space_id, server_id).await.unwrap().unwrap();
        assert_eq!(reg.client_id, "dcr-new");
        assert_eq!(reg.redirect_uri.as_deref(), Some(redirect));
        assert!(!reg.user_configured);

        oauth_repo.save(&stored("custom", true)).await.unwrap();
        assert!(sign_in().save(credentials("dcr-new")).await.is_err());
        let reg = oauth_repo.get(&space_id, server_id).await.unwrap().unwrap();
        assert_eq!(reg.client_id, "custom");
    }

    /// After a rejected client was dropped, a refresh by a connection still
    /// using it can't store it, or its tokens, again.
    #[tokio::test]
    async fn test_a_refresh_never_recreates_a_removed_client() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());
        let connection = DatabaseCredentialStore::new(
            space_id,
            server_id,
            "https://test.example.com",
            Arc::clone(&cred_repo) as Arc<dyn CredentialRepository>,
            Arc::clone(&oauth_repo) as Arc<dyn OutboundOAuthRepository>,
        );

        let refreshed = StoredCredentials::new(
            "rejected-client".to_string(),
            Some(build_token_response(
                "refreshed".to_string(),
                Some("rotated".to_string()),
                Some(std::time::Duration::from_secs(3600)),
            )),
            Vec::new(),
            None,
        );
        assert!(connection.save(refreshed).await.is_err());
        assert!(oauth_repo
            .get(&space_id, server_id)
            .await
            .unwrap()
            .is_none());
        assert!(cred_repo
            .get(&space_id, server_id, &CredentialType::AccessToken)
            .await
            .unwrap()
            .is_none());
    }

    /// A disconnect or disable keeps the tokens and only cancels the sign-in:
    /// a refresh by the connection that was open then still stores the
    /// rotated refresh token (the provider already invalidated the old one).
    #[tokio::test]
    async fn test_refresh_saved_after_a_cancel_that_keeps_the_tokens() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());
        let connection = DatabaseCredentialStore::new(
            space_id,
            server_id,
            "https://test.example.com",
            Arc::clone(&cred_repo) as Arc<dyn CredentialRepository>,
            Arc::clone(&oauth_repo) as Arc<dyn OutboundOAuthRepository>,
        );

        oauth_repo
            .save(&OutboundOAuthRegistration::new(
                space_id,
                server_id,
                "https://test.example.com",
                "client-a",
                "",
            ))
            .await
            .unwrap();

        // Disconnect: lock, cancel the sign-in, release
        let lock = RegistrationGuards::shared().lock(space_id, server_id).await;
        RegistrationGuards::shared().bump(space_id, server_id);
        drop(lock);

        connection
            .save(StoredCredentials::new(
                "client-a".to_string(),
                Some(build_token_response(
                    "refreshed".to_string(),
                    Some("rotated".to_string()),
                    Some(std::time::Duration::from_secs(3600)),
                )),
                Vec::new(),
                None,
            ))
            .await
            .expect("a refresh after a disconnect keeps its rotated tokens");
        let refresh = cred_repo
            .get(&space_id, server_id, &CredentialType::RefreshToken)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refresh.value, "rotated");
    }

    #[tokio::test]
    async fn test_refresh_token_preserved_when_not_in_response() {
        let space_id = Uuid::new_v4();
        let server_id = "test-server";
        let server_url = "https://test.example.com";

        let cred_repo = Arc::new(MockCredentialRepo::new());
        let oauth_repo = Arc::new(MockOAuthRepo::new());

        // Pre-populate with the client and its existing refresh token
        let existing_refresh =
            Credential::refresh_token(space_id, server_id, "original_refresh", None);
        cred_repo.save(&existing_refresh).await.unwrap();
        oauth_repo
            .save(&OutboundOAuthRegistration::new(
                space_id,
                server_id,
                server_url,
                "client-id",
                "",
            ))
            .await
            .unwrap();

        let store = DatabaseCredentialStore::new(
            space_id,
            server_id,
            server_url,
            Arc::clone(&cred_repo) as Arc<dyn CredentialRepository>,
            Arc::clone(&oauth_repo) as Arc<dyn OutboundOAuthRepository>,
        );

        // Save new token response WITHOUT refresh_token
        let token_response = build_token_response(
            "rotated_access".to_string(),
            None, // No refresh token in response
            Some(std::time::Duration::from_secs(3600)),
        );

        let credentials = StoredCredentials::new(
            "client-id".to_string(),
            Some(token_response),
            Vec::new(),
            None,
        );

        store.save(credentials).await.unwrap();

        // Access token should be updated
        let saved_access = cred_repo
            .get(&space_id, server_id, &CredentialType::AccessToken)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_access.value, "rotated_access");

        // Refresh token should still be the original (not overwritten)
        let saved_refresh = cred_repo
            .get(&space_id, server_id, &CredentialType::RefreshToken)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_refresh.value, "original_refresh");
    }
}
