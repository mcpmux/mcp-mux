//! Per-server ordering between an OAuth sign-in, token refreshes and changes
//! to the server's client or credentials.
//!
//! A sign-in reads the server's client registration, then spends seconds on
//! network discovery before it writes anything. Meanwhile the user can save a
//! different pre-registered client, clear it, log out, or disconnect or
//! disable the server. Each server has two generations:
//!
//! - The *flow* generation, bumped by every cancel of the server's sign-in
//!   (disconnect, disable, cancel, and all credential changes).
//! - The *credential* generation, bumped only when the server's client or
//!   credentials change or are deleted (Set/Clear of the client, logout, a
//!   disconnect that clears tokens, removal, an import purge).
//!
//! A sign-in's [`FlowTicket`] needs both unchanged; a connection's ticket
//! (for its token refreshes) only the credential generation, so a refresh in
//! flight when the server is disconnected or disabled, which keep the
//! tokens, still stores the rotated refresh token. Each write happens only
//! while holding the server's registration lock and only with a current
//! ticket.
//!
//! Credential changes hold a [`RegistrationLock`] while they cancel and write.
//! Taking it and releasing it each bump both generations, so a sign-in that
//! started before the release, even one that read the registration between
//! the cancel and the write, can't write afterwards.
//!
//! The guards are process-wide ([`RegistrationGuards::shared`]): every OAuth
//! manager and credential store of the process orders against the same locks,
//! including stores created by HTTP transports.

use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

type ServerKey = (Uuid, String);

/// Shared generation counters and registration locks, keyed by Space and server.
#[derive(Clone, Default)]
pub struct RegistrationGuards {
    flow_generations: Arc<DashMap<ServerKey, u64>>,
    credential_generations: Arc<DashMap<ServerKey, u64>>,
    locks: Arc<DashMap<ServerKey, Arc<Mutex<()>>>>,
}

fn read_generation(map: &DashMap<ServerKey, u64>, space_id: Uuid, server_id: &str) -> u64 {
    map.get(&(space_id, server_id.to_string()))
        .map(|g| *g)
        .unwrap_or(0)
}

fn bump_generation(map: &DashMap<ServerKey, u64>, space_id: Uuid, server_id: &str) {
    *map.entry((space_id, server_id.to_string())).or_insert(0) += 1;
}

impl RegistrationGuards {
    /// Guards private to the caller (tests); the process uses [`Self::shared`].
    pub fn new() -> Self {
        Self::default()
    }

    /// The process-wide guards.
    pub fn shared() -> Self {
        static SHARED: OnceLock<RegistrationGuards> = OnceLock::new();
        SHARED.get_or_init(Self::new).clone()
    }

    /// Invalidate every sign-in that started before this call (a cancel).
    /// Connections keep saving refreshed tokens.
    pub fn bump(&self, space_id: Uuid, server_id: &str) {
        bump_generation(&self.flow_generations, space_id, server_id);
    }

    /// Invalidate every sign-in and every connection's token writes that
    /// started before this call (the server's credentials change).
    pub fn bump_credentials(&self, space_id: Uuid, server_id: &str) {
        bump_generation(&self.credential_generations, space_id, server_id);
        self.bump(space_id, server_id);
    }

    /// Hold the server's registration lock for a change to its client or
    /// credentials. Supersedes every sign-in, and every connection's token
    /// writes, started before the lock is released.
    pub async fn lock_registration(&self, space_id: Uuid, server_id: &str) -> RegistrationLock {
        let guard = self.lock(space_id, server_id).await;
        self.upgrade(space_id, server_id, guard)
    }

    /// Turn the server's held plain lock (from [`Self::lock`]) into a
    /// registration lock, e.g. once a read under it shows there is a change to
    /// make.
    pub fn upgrade(
        &self,
        space_id: Uuid,
        server_id: &str,
        guard: OwnedMutexGuard<()>,
    ) -> RegistrationLock {
        self.bump_credentials(space_id, server_id);
        RegistrationLock {
            guards: self.clone(),
            space_id,
            server_id: server_id.to_string(),
            _guard: guard,
        }
    }

    /// Hold the server's registration lock without changing a generation:
    /// for a write that checks a ticket, or an action that keeps the server's
    /// credentials (disconnect, disable) and only cancels its sign-in.
    pub async fn lock(&self, space_id: Uuid, server_id: &str) -> OwnedMutexGuard<()> {
        let lock = self
            .locks
            .entry((space_id, server_id.to_string()))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        lock.lock_owned().await
    }

    /// A ticket for a sign-in starting now: superseded by any cancel or
    /// credential change.
    pub fn ticket(&self, space_id: Uuid, server_id: &str) -> FlowTicket {
        FlowTicket {
            flow_generation: Some(read_generation(&self.flow_generations, space_id, server_id)),
            ..self.connection_ticket(space_id, server_id)
        }
    }

    /// A ticket for a connection's token writes (refreshes): superseded only
    /// by a credential change.
    pub fn connection_ticket(&self, space_id: Uuid, server_id: &str) -> FlowTicket {
        FlowTicket {
            guards: self.clone(),
            space_id,
            server_id: server_id.to_string(),
            flow_generation: None,
            credential_generation: read_generation(
                &self.credential_generations,
                space_id,
                server_id,
            ),
        }
    }
}

/// A held registration lock (see [`RegistrationGuards::lock_registration`]).
/// Bumps the generation again when released, before unlocking, so a sign-in
/// that took its ticket while the lock was held is superseded too.
pub struct RegistrationLock {
    guards: RegistrationGuards,
    space_id: Uuid,
    server_id: String,
    // Dropped after `Drop::drop` runs, i.e. after the bump.
    _guard: OwnedMutexGuard<()>,
}

impl Drop for RegistrationLock {
    fn drop(&mut self) {
        self.guards.bump_credentials(self.space_id, &self.server_id);
    }
}

/// The generations a sign-in (or a connection) started under.
#[derive(Clone)]
pub struct FlowTicket {
    guards: RegistrationGuards,
    space_id: Uuid,
    server_id: String,
    /// `None` for a connection, which cancels don't supersede.
    flow_generation: Option<u64>,
    credential_generation: u64,
}

impl std::fmt::Debug for FlowTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowTicket")
            .field("space_id", &self.space_id)
            .field("server_id", &self.server_id)
            .field("flow_generation", &self.flow_generation)
            .field("credential_generation", &self.credential_generation)
            .finish()
    }
}

/// The sign-in was cancelled, or its client changed, after it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowSuperseded;

impl std::fmt::Display for FlowSuperseded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the sign-in was cancelled, or the server's OAuth client settings changed, \
             while it was in progress",
        )
    }
}

impl std::error::Error for FlowSuperseded {}

impl FlowTicket {
    /// Whether nothing has superseded the sign-in (or connection) since it
    /// started.
    pub fn is_current(&self) -> bool {
        let credentials_unchanged = read_generation(
            &self.guards.credential_generations,
            self.space_id,
            &self.server_id,
        ) == self.credential_generation;
        let not_cancelled = self.flow_generation.is_none_or(|generation| {
            read_generation(
                &self.guards.flow_generations,
                self.space_id,
                &self.server_id,
            ) == generation
        });
        credentials_unchanged && not_cancelled
    }

    /// Whether this is a sign-in's ticket (not a connection's).
    pub fn is_sign_in(&self) -> bool {
        self.flow_generation.is_some()
    }

    /// Fail when the sign-in has been superseded.
    pub fn check(&self) -> Result<(), FlowSuperseded> {
        if self.is_current() {
            Ok(())
        } else {
            Err(FlowSuperseded)
        }
    }

    /// Take the server's registration lock for a write, failing if the
    /// sign-in has been superseded. Hold the guard until the write is done.
    pub async fn lock_for_write(&self) -> Result<OwnedMutexGuard<()>, FlowSuperseded> {
        let guard = self.guards.lock(self.space_id, &self.server_id).await;
        self.check()?;
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bump_supersedes_tickets_taken_before_it_only() {
        let guards = RegistrationGuards::new();
        let space = Uuid::new_v4();
        let old = guards.ticket(space, "srv");
        let other_server = guards.ticket(space, "other");

        guards.bump(space, "srv");
        let new = guards.ticket(space, "srv");

        assert_eq!(old.check(), Err(FlowSuperseded));
        assert!(old.lock_for_write().await.is_err());
        assert!(new.lock_for_write().await.is_ok());
        assert!(other_server.is_current());
    }

    #[tokio::test]
    async fn a_write_holding_the_lock_finishes_before_a_bump_under_the_lock() {
        let guards = RegistrationGuards::new();
        let space = Uuid::new_v4();
        let ticket = guards.ticket(space, "srv");

        let write = ticket.lock_for_write().await.expect("current");
        let bumper = {
            let guards = guards.clone();
            tokio::spawn(async move {
                let _lock = guards.lock(space, "srv").await;
                guards.bump(space, "srv");
            })
        };
        tokio::task::yield_now().await;
        // The bump waits for the write's lock to be released.
        assert!(ticket.is_current());
        drop(write);
        bumper.await.unwrap();
        assert!(!ticket.is_current());
    }

    #[tokio::test]
    async fn a_ticket_taken_while_a_registration_lock_is_held_is_superseded_on_release() {
        let guards = RegistrationGuards::new();
        let space = Uuid::new_v4();
        let before = guards.ticket(space, "srv");

        let lock = guards.lock_registration(space, "srv").await;
        assert!(
            !before.is_current(),
            "taking the lock supersedes earlier sign-ins"
        );
        // A sign-in starting now may read the registration before the holder writes.
        let during = guards.ticket(space, "srv");
        assert!(during.is_current());

        let blocked = {
            let during = during.clone();
            tokio::spawn(async move { during.lock_for_write().await.is_ok() })
        };
        tokio::task::yield_now().await;
        drop(lock);
        assert!(!blocked.await.unwrap(), "its write waits, then is refused");
        assert!(!during.is_current());
        assert!(guards.ticket(space, "srv").is_current());
    }

    #[tokio::test]
    async fn a_cancel_supersedes_sign_ins_but_not_connections() {
        let guards = RegistrationGuards::new();
        let space = Uuid::new_v4();
        let sign_in = guards.ticket(space, "srv");
        let connection = guards.connection_ticket(space, "srv");

        // Disconnect or disable: keeps the tokens, cancels the sign-in
        let lock = guards.lock(space, "srv").await;
        guards.bump(space, "srv");
        drop(lock);
        assert!(!sign_in.is_current());
        assert!(
            connection.lock_for_write().await.is_ok(),
            "a refresh in flight still stores its rotated tokens"
        );

        // Logout or a client change supersedes both
        drop(guards.lock_registration(space, "srv").await);
        assert!(!connection.is_current());
        assert!(guards.connection_ticket(space, "srv").is_current());
    }

    #[test]
    fn shared_guards_are_one_registry() {
        let space = Uuid::new_v4();
        let ticket = RegistrationGuards::shared().ticket(space, "srv");
        RegistrationGuards::shared().bump(space, "srv");
        assert!(!ticket.is_current());
    }
}
