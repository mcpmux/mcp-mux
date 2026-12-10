//! OAuthEventHandler marks a server signed in only for a sign-in that is
//! still current when it handles the success.

use std::sync::Arc;
use std::time::Duration;

use mcpmux_core::{InstalledServer, InstalledServerRepository};
use mcpmux_gateway::consumers::OAuthEventHandler;
use mcpmux_gateway::pool::{FlowTicket, RegistrationGuards};
use mcpmux_gateway::OAuthCompleteEvent;
use tests::mocks::MockInstalledServerRepository;
use uuid::Uuid;

fn success(space_id: Uuid, ticket: FlowTicket) -> OAuthCompleteEvent {
    OAuthCompleteEvent {
        space_id,
        server_id: "srv".to_string(),
        success: true,
        error: None,
        flow_state: "state".to_string(),
        cancelled: false,
        ticket: Some(ticket),
    }
}

async fn signed_in(repo: &MockInstalledServerRepository, space_id: Uuid) -> bool {
    repo.get_by_server_id(&space_id.to_string(), "srv")
        .await
        .unwrap()
        .expect("installed")
        .oauth_connected
}

#[tokio::test]
async fn a_success_superseded_by_a_logout_does_not_mark_the_server_signed_in() {
    let space_id = Uuid::new_v4();
    let repo = Arc::new(
        MockInstalledServerRepository::new().with_server(InstalledServer::new(
            space_id.to_string(),
            "srv".to_string(),
        )),
    );
    let (tx, rx) = tokio::sync::broadcast::channel(4);
    Arc::new(OAuthEventHandler::new(repo.clone())).start(rx);

    // The sign-in succeeded, then a logout ran before the handler did.
    let stale = RegistrationGuards::shared().ticket(space_id, "srv");
    drop(
        RegistrationGuards::shared()
            .lock_registration(space_id, "srv")
            .await,
    );
    tx.send(success(space_id, stale)).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!signed_in(&repo, space_id).await, "the logout stands");

    // A current sign-in is recorded.
    let current = RegistrationGuards::shared().ticket(space_id, "srv");
    tx.send(success(space_id, current)).unwrap();
    for _ in 0..40 {
        if signed_in(&repo, space_id).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("a current sign-in must set oauth_connected");
}
