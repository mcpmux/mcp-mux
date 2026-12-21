//! A connection that finishes after its server was changed mid-connect is
//! dropped, not kept in the pool.
//!
//! Its credential store took its ticket during the change, so it could never
//! save a refreshed token; and an instance a disable or disconnect already
//! removed would have nothing to close it.

use std::collections::HashMap;
use std::sync::Arc;

use mcpmux_gateway::pool::{
    ConnectionContext, ConnectionResult, PoolService, RegistrationGuards, ResolvedTransport,
};
use rmcp::{
    model::*,
    service::RequestContext,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ErrorData as McpError, RoleServer, ServerHandler,
};
use tests::services::test_pool_service;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Holds `tools/list` (part of every connect) until the test opens the gate.
#[derive(Clone)]
struct GatedServer {
    reached: Arc<Notify>,
    gate: Arc<Mutex<()>>,
}

impl ServerHandler for GatedServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::new("gated-test-server", "1.0.0");
        info
    }

    async fn list_tools(
        &self,
        _params: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.reached.notify_one();
        drop(self.gate.lock().await);
        Ok(ListToolsResult::with_all_items(vec![]))
    }
}

struct Harness {
    pool: Arc<PoolService>,
    ctx: ConnectionContext,
    server: GatedServer,
    shutdown: CancellationToken,
}

impl Harness {
    async fn start() -> Self {
        let server = GatedServer {
            reached: Arc::new(Notify::new()),
            gate: Arc::new(Mutex::new(())),
        };
        let shutdown = CancellationToken::new();
        let mut config = StreamableHttpServerConfig::default();
        config.cancellation_token = shutdown.child_token();
        let handler = server.clone();
        let service = StreamableHttpService::new(
            move || Ok(handler.clone()),
            Arc::new(LocalSessionManager::default()),
            config,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://127.0.0.1:{}/mcp",
            listener.local_addr().unwrap().port()
        );
        let token = shutdown.clone();
        tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
                .with_graceful_shutdown(async move { token.cancelled().await })
                .await
                .unwrap();
        });
        let ctx = ConnectionContext::new(
            Uuid::new_v4(),
            "gated",
            ResolvedTransport::Http {
                url,
                headers: HashMap::new(),
            },
        );
        Self {
            pool: test_pool_service(),
            ctx,
            server,
            shutdown,
        }
    }

    /// Start a connect and return once it is waiting in `tools/list`, with the
    /// gate held.
    async fn connect_until_gated(
        &self,
    ) -> (
        tokio::task::JoinHandle<ConnectionResult>,
        tokio::sync::OwnedMutexGuard<()>,
    ) {
        let gate = self.server.gate.clone().lock_owned().await;
        let reached = self.server.reached.notified();
        let pool = self.pool.clone();
        let ctx = self.ctx.clone();
        let connect = tokio::spawn(async move { pool.connect_server(&ctx).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), reached)
            .await
            .expect("the connect reaches tools/list");
        (connect, gate)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[tokio::test]
async fn a_connect_overlapping_a_credential_change_is_superseded_and_dropped() {
    let h = Harness::start().await;
    let (connect, gate) = h.connect_until_gated().await;

    // E.g. the user saves new OAuth client settings: the connect finishes while
    // the change still holds the lock.
    let change = RegistrationGuards::shared()
        .lock_registration(h.ctx.space_id, &h.ctx.server_id)
        .await;
    drop(gate);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!connect.is_finished(), "the check waits for the change");
    drop(change);

    let result = connect.await.unwrap();
    assert!(
        matches!(result, ConnectionResult::Superseded { .. }),
        "{result:?}"
    );
    assert!(h
        .pool
        .get_instance(h.ctx.space_id, &h.ctx.server_id)
        .is_none());

    // The next connect has a current ticket.
    let result = h.pool.connect_server(&h.ctx).await;
    assert!(
        matches!(result, ConnectionResult::Connected { .. }),
        "{result:?}"
    );
    assert!(h
        .pool
        .get_instance(h.ctx.space_id, &h.ctx.server_id)
        .is_some_and(|instance| instance.is_healthy()));
}

#[tokio::test]
async fn a_connect_whose_instance_was_removed_meanwhile_is_dropped() {
    let h = Harness::start().await;
    let (connect, gate) = h.connect_until_gated().await;

    // Disable or disconnect: removes the instance, keeps the credentials.
    h.pool.remove_instance(h.ctx.space_id, &h.ctx.server_id);
    drop(gate);

    let result = connect.await.unwrap();
    assert!(
        matches!(result, ConnectionResult::Superseded { .. }),
        "{result:?}"
    );
    assert!(h
        .pool
        .get_instance(h.ctx.space_id, &h.ctx.server_id)
        .is_none());
}

#[tokio::test]
async fn a_cancel_during_a_connect_keeps_it() {
    let h = Harness::start().await;
    let (connect, gate) = h.connect_until_gated().await;

    // A sign-in cancelled elsewhere (flow generation only) changes nothing the
    // connection uses.
    RegistrationGuards::shared().bump(h.ctx.space_id, &h.ctx.server_id);
    drop(gate);

    let result = connect.await.unwrap();
    assert!(
        matches!(result, ConnectionResult::Connected { .. }),
        "{result:?}"
    );
    assert!(h
        .pool
        .get_instance(h.ctx.space_id, &h.ctx.server_id)
        .is_some_and(|instance| instance.is_healthy()));
}
