//! Pool Service - Orchestrator for MCP server connections
//!
//! PoolService is the main entry point for managing server connections.
//! It orchestrates ConnectionService, FeatureService, and maintains the
//! map of active server instances.
//!
//! Key responsibilities:
//! - Managing active server instances (per space+server)
//! - Coordinating connect/disconnect operations
//! - Bulk connect on startup (reconnect_all_enabled)
//! - Providing access to server instances for routing

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use dashmap::DashMap;
use serde_json::Value;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::connection::{ConnectionResult, ConnectionService};
use super::context::ConnectionContext;
use super::features::{CachedFeatures, FeatureService};
use super::instance::{InstanceKey, InstanceState, ServerInstance};
use super::oauth::OutboundOAuthManager;
use super::registration_guard::{FlowTicket, RegistrationGuards};
use super::token::TokenService;
use super::transport::{ResolvedTransport, TransportType};

/// Check if an error string indicates an authentication/authorization failure
fn is_auth_error(error_str: &str) -> bool {
    let lower = error_str.to_lowercase();
    let indicators = [
        "401",
        "unauthorized",
        "invalid_token",
        "token expired",
        "access token",
    ];
    indicators.iter().any(|s| lower.contains(s))
}

/// Result of bulk reconnect operation
#[derive(Debug, Default)]
pub struct ReconnectResult {
    /// Successfully connected servers
    pub connected: Vec<(String, Uuid)>,
    /// Servers that were already connected (reused)
    pub reused: Vec<(String, Uuid)>,
    /// Failed connections with error messages
    pub failed: Vec<(String, Uuid, String)>,
    /// Servers requiring OAuth interaction
    pub needs_oauth: Vec<(String, Uuid)>,
}

impl ReconnectResult {
    pub fn total_success(&self) -> usize {
        self.connected.len() + self.reused.len()
    }

    pub fn total_failed(&self) -> usize {
        self.failed.len() + self.needs_oauth.len()
    }
}

/// Pool statistics
#[derive(Debug, Clone, Default)]
pub struct PoolStats {
    pub total_instances: usize,
    pub connected_instances: usize,
    pub connecting_instances: usize,
    pub failed_instances: usize,
    pub oauth_pending_instances: usize,
}

/// Pool Service - main orchestrator for server connections
pub struct PoolService {
    /// Active server instances keyed by (space_id, server_id)
    instances: DashMap<(Uuid, String), Arc<ServerInstance>>,
    /// Per-(space, server) connect mutex. Serializes `connect_server` so two
    /// concurrent callers can't both miss the `instances` check, both insert
    /// (second overwriting the first), and both spawn real backend
    /// connections — two live child processes for stdio servers. Entries are
    /// never removed: the key space is bounded by configured servers.
    connect_locks: DashMap<(Uuid, String), Arc<tokio::sync::Mutex<()>>>,
    /// Set at the start of [`PoolService::shutdown`]. Once set, no further
    /// connections are admitted, so the final drain cannot be raced by a
    /// `connect_server` that inserts (and spawns) after the snapshot.
    shutting_down: AtomicBool,
    /// Connection service
    connection_service: Arc<ConnectionService>,
    /// Feature service
    feature_service: Arc<FeatureService>,
    /// Token service (exposed for routing)
    token_service: Arc<TokenService>,
}

impl PoolService {
    pub fn new(
        connection_service: Arc<ConnectionService>,
        feature_service: Arc<FeatureService>,
        token_service: Arc<TokenService>,
    ) -> Self {
        Self {
            instances: DashMap::new(),
            connect_locks: DashMap::new(),
            shutting_down: AtomicBool::new(false),
            connection_service,
            feature_service,
            token_service,
        }
    }

    /// Get the token service for token operations
    pub fn token_service(&self) -> Arc<TokenService> {
        self.token_service.clone()
    }

    /// Get the feature service for feature resolution
    pub fn feature_service(&self) -> Arc<FeatureService> {
        self.feature_service.clone()
    }

    /// Get the OAuth manager for checking pending flows
    pub fn oauth_manager(&self) -> Arc<OutboundOAuthManager> {
        self.connection_service.oauth_manager()
    }

    /// Read a resource from a backend server
    ///
    /// On auth errors, automatically reconnects the server and retries once.
    pub async fn read_resource(
        &self,
        space_id: Uuid,
        server_id: &str,
        uri: &str,
    ) -> Result<Vec<Value>> {
        match self.try_read_resource(space_id, server_id, uri).await {
            Ok(content) => Ok(content),
            Err(e) if is_auth_error(&e.to_string()) => {
                warn!(
                    "[PoolService] Auth error on read_resource for {}/{}, attempting auto-reconnect",
                    server_id, uri
                );
                match self.reconnect_instance(space_id, server_id).await {
                    ConnectionResult::Connected { .. } => {
                        info!(
                            "[PoolService] Reconnected {}, retrying read_resource",
                            server_id
                        );
                        self.try_read_resource(space_id, server_id, uri).await
                    }
                    _ => Err(anyhow::anyhow!(
                        "Server '{}' auth error on read_resource. Auto-reconnect failed. Please disconnect and connect again.",
                        server_id
                    )),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Internal: attempt to read a resource without retry logic
    async fn try_read_resource(
        &self,
        space_id: Uuid,
        server_id: &str,
        uri: &str,
    ) -> Result<Vec<Value>> {
        let instance = self
            .get_instance(space_id, server_id)
            .ok_or_else(|| anyhow::anyhow!("Server not connected: {}", server_id))?;

        let client_handle = instance.with_client(|client| client.peer().clone());

        match client_handle {
            Some(client) => {
                use rmcp::model::ReadResourceRequestParams;

                let params = ReadResourceRequestParams::new(uri);

                let res = client
                    .read_resource(params)
                    .await
                    .map_err(|e| anyhow::anyhow!("MCP read_resource failed: {}", e))?;

                let content: Vec<Value> = res
                    .contents
                    .into_iter()
                    .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
                    .collect();

                Ok(content)
            }
            None => Err(anyhow::anyhow!("Server instance has no active client")),
        }
    }

    /// Get a prompt from a backend server
    ///
    /// On auth errors, automatically reconnects the server and retries once.
    pub async fn get_prompt(
        &self,
        space_id: Uuid,
        server_id: &str,
        prompt_name: &str,
        arguments: Option<serde_json::Map<String, Value>>,
    ) -> Result<Value> {
        match self
            .try_get_prompt(space_id, server_id, prompt_name, arguments.clone())
            .await
        {
            Ok(value) => Ok(value),
            Err(e) if is_auth_error(&e.to_string()) => {
                warn!(
                    "[PoolService] Auth error on get_prompt for {}/{}, attempting auto-reconnect",
                    server_id, prompt_name
                );
                match self.reconnect_instance(space_id, server_id).await {
                    ConnectionResult::Connected { .. } => {
                        info!(
                            "[PoolService] Reconnected {}, retrying get_prompt",
                            server_id
                        );
                        self.try_get_prompt(space_id, server_id, prompt_name, arguments)
                            .await
                    }
                    _ => Err(anyhow::anyhow!(
                        "Server '{}' auth error on get_prompt. Auto-reconnect failed. Please disconnect and connect again.",
                        server_id
                    )),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Internal: attempt to get a prompt without retry logic
    async fn try_get_prompt(
        &self,
        space_id: Uuid,
        server_id: &str,
        prompt_name: &str,
        arguments: Option<serde_json::Map<String, Value>>,
    ) -> Result<Value> {
        let instance = self
            .get_instance(space_id, server_id)
            .ok_or_else(|| anyhow::anyhow!("Server not connected: {}", server_id))?;

        let client_handle = instance.with_client(|client| client.peer().clone());

        match client_handle {
            Some(client) => {
                use rmcp::model::GetPromptRequestParams;

                let mut params = GetPromptRequestParams::new(prompt_name);
                params.arguments = arguments;

                let res = client
                    .get_prompt(params)
                    .await
                    .map_err(|e| anyhow::anyhow!("MCP get_prompt failed: {}", e))?;

                // Return the full response as JSON
                serde_json::to_value(res)
                    .map_err(|e| anyhow::anyhow!("Failed to serialize prompt response: {}", e))
            }
            None => Err(anyhow::anyhow!("Server instance has no active client")),
        }
    }

    /// Connect a server for a space
    pub async fn connect_server(&self, ctx: &ConnectionContext) -> ConnectionResult {
        let key = (ctx.space_id, ctx.server_id.to_string());

        // Single-flight per key: the late caller waits, then reuses the
        // winner's instance via the health check below instead of racing it.
        // (Clone the Arc out so the DashMap entry guard drops before .await.)
        let connect_lock = self
            .connect_locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _connect_guard = connect_lock.lock().await;

        if self.is_shutting_down() {
            return ConnectionResult::Failed {
                error: "Gateway is stopping or stopped".to_string(),
            };
        }

        // Check for existing instance. Clone the Arc out of the DashMap so
        // no shard guard is held across the reconnect `.await` below.
        let existing = self.instances.get(&key).map(|e| e.value().clone());
        if let Some(instance) = existing {
            if instance.is_healthy() {
                debug!(
                    "[PoolService] Reusing existing instance for {}/{}",
                    ctx.space_id, ctx.server_id
                );

                return ConnectionResult::Connected {
                    reused: true,
                    // Empty cached features - they're already in DB
                    features: CachedFeatures::default(),
                };
            }

            // Existing instance but not healthy - reconnect through it
            let ticket =
                RegistrationGuards::shared().connection_ticket(ctx.space_id, &ctx.server_id);
            let result = self
                .connection_service
                .connect_with_instance(ctx, &instance, &self.feature_service)
                .await;
            let result = self
                .reap_if_superseded(&key, &instance, &ticket, result)
                .await;
            return self.reap_if_shutting_down(&key, &instance, result).await;
        }

        // Create new instance
        let transport_type = match &ctx.transport {
            ResolvedTransport::Stdio { .. } => TransportType::Stdio,
            ResolvedTransport::Http { .. } => TransportType::Http,
        };

        // Use proper InstanceKey constructors that include the URL
        let instance_key = match &ctx.transport {
            ResolvedTransport::Stdio {
                command, args, env, ..
            } => InstanceKey::stdio(ctx.space_id, command, args, env),
            ResolvedTransport::Http { url, headers, .. } => {
                InstanceKey::http(ctx.space_id, url, headers)
            }
        };

        let instance = Arc::new(ServerInstance::new(
            instance_key,
            ctx.server_id.to_string(),
            transport_type,
        ));

        // Store instance - keyed by (space_id, server_id) for complete isolation
        self.instances.insert(key.clone(), instance.clone());

        // Connect through connection service
        let ticket = RegistrationGuards::shared().connection_ticket(ctx.space_id, &ctx.server_id);
        let result = self
            .connection_service
            .connect_with_instance(ctx, &instance, &self.feature_service)
            .await;
        let result = self
            .reap_if_superseded(&key, &instance, &ticket, result)
            .await;

        // If connection failed completely (or its sign-in was superseded),
        // remove the instance, unless a newer connect has replaced it
        if matches!(
            result,
            ConnectionResult::Failed { .. } | ConnectionResult::Superseded { .. }
        ) {
            self.instances
                .remove_if(&key, |_, current| Arc::ptr_eq(current, &instance));
        }

        self.reap_if_shutting_down(&key, &instance, result).await
    }

    /// Drop a connection that completed after a change to the server's
    /// credentials (client Set/Clear, logout, removal) began, or after an
    /// action that removed its instance (disable, disconnect).
    ///
    /// Its credential store took its ticket during the change, so it could
    /// never save a refreshed token; and an instance no longer in the pool has
    /// nothing that would close it. Checked under the server's registration
    /// lock, which a change holds until it has superseded such tickets.
    async fn reap_if_superseded(
        &self,
        key: &(Uuid, String),
        instance: &Arc<ServerInstance>,
        ticket: &FlowTicket,
        result: ConnectionResult,
    ) -> ConnectionResult {
        if !matches!(result, ConnectionResult::Connected { .. }) {
            return result;
        }
        let superseded = {
            let _lock = RegistrationGuards::shared().lock(key.0, &key.1).await;
            let in_pool = self
                .instances
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current.value(), instance));
            !ticket.is_current() || !in_pool
        };
        if !superseded {
            return result;
        }
        info!(
            "[PoolService] Dropping the connection to {}/{}: \
             its server was changed while it connected",
            key.0, key.1
        );
        instance.shutdown().await;
        self.instances
            .remove_if(key, |_, current| Arc::ptr_eq(current, instance));
        ConnectionResult::Superseded {
            reason: "the server was disconnected, or its OAuth client or sign-in changed, \
                     while it was connecting"
                .to_string(),
        }
    }

    /// Drop a connection that completed after [`PoolService::shutdown`] began.
    ///
    /// Without this, a `connect_server` that was already past the
    /// `shutting_down` check can populate an instance the drain has already
    /// shut down, leaving a live stdio process behind once the gateway reports
    /// stopped.
    async fn reap_if_shutting_down(
        &self,
        key: &(Uuid, String),
        instance: &Arc<ServerInstance>,
        result: ConnectionResult,
    ) -> ConnectionResult {
        if !self.is_shutting_down() {
            return result;
        }
        instance.shutdown().await;
        self.instances
            .remove_if(key, |_, current| Arc::ptr_eq(current, instance));
        ConnectionResult::Failed {
            error: "Pool shut down while this connection was being established".to_string(),
        }
    }

    /// Remove instance only (for disable - keeps tokens)
    pub fn remove_instance(&self, space_id: Uuid, server_id: &str) {
        let key = (space_id, server_id.to_string());

        if let Some((_, _instance)) = self.instances.remove(&key) {
            info!(
                "[PoolService] Removed instance for {}/{} (tokens preserved)",
                space_id, server_id
            );
        }
    }

    /// Whether [`PoolService::shutdown`] has begun. A shut-down pool never
    /// admits connections again; the next gateway start builds a new one.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Close every live backend connection without changing persisted credentials.
    ///
    /// This is used when the gateway stops or the desktop app exits. In
    /// particular, closing a stdio connection releases its process transport;
    /// on Windows that terminates the whole Job Object, including descendants
    /// created by wrappers such as `npx`.
    pub async fn shutdown(&self) {
        // Admit no further connections before draining, so nothing new can be
        // inserted (and spawned) behind the sweeps below.
        self.shutting_down.store(true, Ordering::SeqCst);

        // Release the shared OAuth loopback callback server sockets (IPv4 + IPv6)
        // alongside the drain, not after it: callers bound the whole shutdown
        // with a timeout, and a slow drain must not leave the callback port held
        // for the next gateway start, which would then fall back to another port.
        let oauth_manager = self.connection_service.oauth_manager();
        let release_callback = oauth_manager.shutdown_callback_server();

        let drain = async {
            // Close established connections first, so waiting on a slow in-flight
            // connect below can never delay them past a caller's timeout.
            let total = self.drain_instances().await;

            // Wait for connects that were already past the flag check. Each holds
            // its key's lock until it has reaped its own instance
            // (`reap_if_shutting_down`), so once every lock has been acquired none
            // is still spawning. Locks created after the flag was set belong to
            // callers that will see it and bail.
            let locks: Vec<_> = self
                .connect_locks
                .iter()
                .map(|entry| Arc::clone(entry.value()))
                .collect();
            for lock in locks {
                drop(lock.lock().await);
            }

            // Anything inserted between the first sweep and those connects ending.
            total + self.drain_instances().await
        };

        let ((), total) = tokio::join!(release_callback, drain);

        info!(
            "[PoolService] Released {} backend connection(s) for gateway shutdown",
            total
        );
    }

    /// Remove and close every instance currently in the map.
    ///
    /// Removes key by key rather than `clear()`ing: an instance inserted after
    /// the snapshot stays in the map for the next sweep instead of being
    /// dropped without an awaited shutdown.
    async fn drain_instances(&self) -> usize {
        let keys: Vec<_> = self
            .instances
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        let instances: Vec<_> = keys
            .iter()
            .filter_map(|key| self.instances.remove(key).map(|(_, instance)| instance))
            .collect();
        futures::future::join_all(instances.iter().map(|instance| instance.shutdown())).await;
        instances.len()
    }

    /// Disconnect a server (logout - clears tokens but keeps DCR)
    pub async fn disconnect_server(&self, space_id: Uuid, server_id: &str) -> Result<()> {
        // Held until the tokens are cleared: a sign-in saving tokens finishes
        // first, and one that is still running can't save them afterwards.
        let _registration_lock = self
            .connection_service
            .oauth_manager()
            .lock_client_registration(space_id, server_id)
            .await;

        // Cancel any pending OAuth flows first
        self.connection_service
            .oauth_manager()
            .cancel_flow_for_space(space_id, server_id);

        // Remove instance
        self.remove_instance(space_id, server_id);

        // Disconnect through connection service (clears tokens, marks features unavailable)
        self.connection_service
            .disconnect(space_id, server_id, &self.feature_service)
            .await
    }

    /// Get an instance for a space/server pair
    pub fn get_instance(&self, space_id: Uuid, server_id: &str) -> Option<Arc<ServerInstance>> {
        self.instances
            .get(&(space_id, server_id.to_string()))
            .map(|r| r.clone())
    }

    /// Check if a server is connected
    pub fn is_connected(&self, space_id: Uuid, server_id: &str) -> bool {
        self.get_instance(space_id, server_id)
            .map(|i| i.is_healthy())
            .unwrap_or(false)
    }

    /// Get all instances for a space
    pub fn instances_for_space(&self, space_id: Uuid) -> Vec<Arc<ServerInstance>> {
        self.instances
            .iter()
            .filter(|entry| entry.key().0 == space_id)
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Get pool statistics
    pub fn stats(&self) -> PoolStats {
        let mut stats = PoolStats::default();

        for entry in self.instances.iter() {
            stats.total_instances += 1;
            match entry.value().state() {
                InstanceState::Connected => stats.connected_instances += 1,
                InstanceState::Connecting => stats.connecting_instances += 1,
                InstanceState::Failed => stats.failed_instances += 1,
                InstanceState::OAuthPending => stats.oauth_pending_instances += 1,
                InstanceState::Disconnected => {}
            }
        }

        stats
    }

    /// Reconnect an existing instance (e.g., after OAuth completes)
    ///
    /// This is called when OAuth flow completes to reconnect with the new token.
    /// Uses the connection service to reconnect using stored credentials.
    pub async fn reconnect_instance(&self, space_id: Uuid, server_id: &str) -> ConnectionResult {
        let key = (space_id, server_id.to_string());

        if self.is_shutting_down() {
            return ConnectionResult::Failed {
                error: "Gateway is stopping or stopped".to_string(),
            };
        }

        // Get existing instance
        let instance = match self.instances.get(&key) {
            Some(inst) => inst.clone(),
            None => {
                info!(
                    "[PoolService] No instance found for {}/{}, cannot reconnect",
                    space_id, server_id
                );
                return ConnectionResult::Failed {
                    error: "No instance found to reconnect".to_string(),
                };
            }
        };

        info!(
            "[PoolService] Reconnecting instance for {}/{} after OAuth",
            space_id, server_id
        );

        // Reconnect using connection service with OAuth tokens
        let ticket = RegistrationGuards::shared().connection_ticket(space_id, server_id);
        let result = self
            .connection_service
            .reconnect_after_oauth(space_id, server_id, &instance, &self.feature_service)
            .await;
        let result = self
            .reap_if_superseded(&key, &instance, &ticket, result)
            .await;
        // Not serialized with shutdown() via the connect lock, so a reconnect
        // that finishes after the drain closes its own client here.
        self.reap_if_shutting_down(&key, &instance, result).await
    }

    /// Disconnect all servers in a space
    pub async fn disconnect_space(&self, space_id: Uuid) -> Result<()> {
        let server_ids: Vec<String> = self
            .instances
            .iter()
            .filter(|entry| entry.key().0 == space_id)
            .map(|entry| entry.key().1.clone())
            .collect();

        for server_id in server_ids {
            if let Err(e) = self.disconnect_server(space_id, &server_id).await {
                warn!(
                    "[PoolService] Failed to disconnect {}/{}: {}",
                    space_id, server_id, e
                );
            }
        }

        Ok(())
    }

    /// Reconnect all enabled servers on startup
    ///
    /// This is called when the gateway starts to restore connections
    /// for servers that were previously connected.
    pub async fn reconnect_all_enabled<F>(
        &self,
        installed_servers: Vec<InstalledServerInfo>,
        get_config: F,
    ) -> ReconnectResult
    where
        F: Fn(&InstalledServerInfo) -> Option<ResolvedTransport>,
    {
        let mut result = ReconnectResult::default();

        info!(
            "[PoolService] Reconnecting {} enabled servers",
            installed_servers.len()
        );

        for server in installed_servers {
            // Skip servers that don't have OAuth credentials if they require OAuth
            if server.requires_oauth && !server.has_credentials {
                debug!(
                    "[PoolService] Skipping {} - requires OAuth but no credentials",
                    server.server_id
                );
                result
                    .needs_oauth
                    .push((server.server_id.clone(), server.space_id));
                continue;
            }

            // Get transport config
            let config = match get_config(&server) {
                Some(c) => c,
                None => {
                    warn!("[PoolService] No transport config for {}", server.server_id);
                    result.failed.push((
                        server.server_id.clone(),
                        server.space_id,
                        "No transport config".to_string(),
                    ));
                    continue;
                }
            };

            // Attempt connection (auto-reconnect mode - no browser opening)
            let ctx = ConnectionContext::new(server.space_id, server.server_id.clone(), config)
                .with_auto_reconnect(true);
            match self.connect_server(&ctx).await {
                ConnectionResult::Connected { reused, .. } => {
                    if reused {
                        result.reused.push((server.server_id, server.space_id));
                    } else {
                        result.connected.push((server.server_id, server.space_id));
                    }
                }
                ConnectionResult::OAuthRequired { .. } => {
                    result.needs_oauth.push((server.server_id, server.space_id));
                }
                ConnectionResult::Failed { error } => {
                    result
                        .failed
                        .push((server.server_id, server.space_id, error));
                }
                // Only a manual connect starts a sign-in that can be superseded
                ConnectionResult::Superseded { reason } => {
                    debug!(
                        "[PoolService] Reconnect of {} superseded: {}",
                        server.server_id, reason
                    );
                }
            }
        }

        info!(
            "[PoolService] Reconnect complete: {} connected, {} reused, {} failed, {} need OAuth",
            result.connected.len(),
            result.reused.len(),
            result.failed.len(),
            result.needs_oauth.len()
        );

        result
    }

    /// Get the server URL for an instance (for OAuth token refresh).
    /// Returns None for STDIO transports or if instance not found.
    pub fn get_server_url(&self, space_id: Uuid, server_id: &str) -> Option<String> {
        self.get_instance(space_id, server_id)
            .and_then(|instance| instance.get_url())
    }
}

/// Info about an installed server for reconnection
#[derive(Debug, Clone)]
pub struct InstalledServerInfo {
    pub space_id: Uuid,
    pub server_id: String,
    pub requires_oauth: bool,
    pub has_credentials: bool,
}
