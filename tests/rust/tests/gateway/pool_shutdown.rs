//! PoolService shutdown tests
//!
//! Once the gateway stops, its pool must never spawn another backend: every
//! connect path is refused, and shutdown itself returns promptly.

use std::collections::HashMap;
use std::time::Duration;

use mcpmux_gateway::pool::{ConnectionContext, ConnectionResult, ResolvedTransport};
use tests::services::test_pool_service;
use uuid::Uuid;

fn stdio_ctx(space_id: Uuid, server_id: &str) -> ConnectionContext {
    ConnectionContext::new(
        space_id,
        server_id,
        ResolvedTransport::Stdio {
            // Must never run: a refused connect does not spawn anything.
            command: "mcpmux-test-command-that-does-not-exist".to_string(),
            args: vec![],
            env: HashMap::new(),
            redact: vec![],
        },
    )
}

#[tokio::test]
async fn shutdown_of_idle_pool_returns_promptly() {
    let pool = test_pool_service();
    assert!(!pool.is_shutting_down());

    tokio::time::timeout(Duration::from_secs(1), pool.shutdown())
        .await
        .expect("shutdown of an idle pool should not block");

    assert!(pool.is_shutting_down());
    assert_eq!(pool.stats().total_instances, 0);
}

#[tokio::test]
async fn connect_after_shutdown_is_refused_without_creating_an_instance() {
    let pool = test_pool_service();
    let space_id = Uuid::new_v4();
    pool.shutdown().await;

    let result = pool.connect_server(&stdio_ctx(space_id, "server-1")).await;

    match result {
        ConnectionResult::Failed { error } => {
            assert!(error.contains("stopping or stopped"), "{error}")
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(pool.get_instance(space_id, "server-1").is_none());
    assert_eq!(pool.stats().total_instances, 0);
}

#[tokio::test]
async fn reconnect_after_shutdown_is_refused() {
    let pool = test_pool_service();
    pool.shutdown().await;

    let result = pool.reconnect_instance(Uuid::new_v4(), "server-1").await;

    match result {
        ConnectionResult::Failed { error } => {
            assert!(error.contains("stopping or stopped"), "{error}")
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn shutdown_is_idempotent() {
    let pool = test_pool_service();
    pool.shutdown().await;

    tokio::time::timeout(Duration::from_secs(1), pool.shutdown())
        .await
        .expect("a second shutdown should return immediately");

    assert!(pool.is_shutting_down());
}

#[tokio::test]
async fn a_slow_drain_still_releases_the_oauth_callback_port() {
    let pool = test_pool_service();
    pool.oauth_manager()
        .ensure_callback_port()
        .await
        .expect("callback server starts");

    // A backend that accepts connections and never answers keeps a connect,
    // and its connect lock, in flight past the caller's shutdown timeout.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap();
    let acceptor = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            held.push(socket);
        }
    });
    let connecting = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let ctx = ConnectionContext::new(
                Uuid::new_v4(),
                "silent-http",
                ResolvedTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: HashMap::new(),
                },
            )
            .with_auto_reconnect(true);
            pool.connect_server(&ctx).await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Callers bound shutdown with a timeout (POOL_SHUTDOWN_TIMEOUT); the drain
    // can't finish here, but the callback port must be released regardless.
    let _ = tokio::time::timeout(Duration::from_millis(500), pool.shutdown()).await;
    assert_eq!(
        pool.oauth_manager().current_callback_port().await,
        None,
        "the callback server must be released even when the drain times out"
    );

    connecting.abort();
    acceptor.abort();
}
