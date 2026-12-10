//! Per-server ordering between an OAuth sign-in and changes to its client.
//!
//! A sign-in reads the server's client registration, then spends seconds on
//! network discovery before it writes anything. Meanwhile the user can save a
//! different pre-registered client, clear it, or disconnect the server. Those
//! actions cancel the server's flow, which bumps the server's *generation*.
//! A sign-in remembers the generation it started under and makes each of its
//! writes (registration, tokens, the pending-flow entry) only while holding the
//! server's registration lock and only if the generation is unchanged.
//!
//! Set, Clear, logout and disconnect hold a [`RegistrationLock`] while they
//! cancel and write. Taking it and releasing it each bump the generation, so a
//! sign-in that started before the release, even one that read the
//! registration between the cancel and the write, can't write afterwards.
//! Token refreshes outside a sign-in take the same lock for their writes, so
//! their check of the stored client and their write happen together.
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
    generations: Arc<DashMap<ServerKey, u64>>,
    locks: Arc<DashMap<ServerKey, Arc<Mutex<()>>>>,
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

    /// The server's current generation.
    pub fn generation(&self, space_id: Uuid, server_id: &str) -> u64 {
        self.generations
            .get(&(space_id, server_id.to_string()))
            .map(|g| *g)
            .unwrap_or(0)
    }

    /// Invalidate every sign-in that started before this call.
    pub fn bump(&self, space_id: Uuid, server_id: &str) {
        *self
            .generations
            .entry((space_id, server_id.to_string()))
            .or_insert(0) += 1;
    }

    /// Hold the server's registration lock for a change to its client or
    /// credentials. Supersedes every sign-in started before the lock is
    /// released.
    pub async fn lock_registration(&self, space_id: Uuid, server_id: &str) -> RegistrationLock {
        let guard = self.lock(space_id, server_id).await;
        self.bump(space_id, server_id);
        RegistrationLock {
            guards: self.clone(),
            space_id,
            server_id: server_id.to_string(),
            _guard: guard,
        }
    }

    /// Hold the server's registration lock (for a write that checks a ticket
    /// or the stored client itself).
    pub async fn lock(&self, space_id: Uuid, server_id: &str) -> OwnedMutexGuard<()> {
        let lock = self
            .locks
            .entry((space_id, server_id.to_string()))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        lock.lock_owned().await
    }

    /// A ticket for a sign-in starting now.
    pub fn ticket(&self, space_id: Uuid, server_id: &str) -> FlowTicket {
        FlowTicket {
            guards: self.clone(),
            space_id,
            server_id: server_id.to_string(),
            generation: self.generation(space_id, server_id),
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
        self.guards.bump(self.space_id, &self.server_id);
    }
}

/// The generation a sign-in started under.
#[derive(Clone)]
pub struct FlowTicket {
    guards: RegistrationGuards,
    space_id: Uuid,
    server_id: String,
    generation: u64,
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
    /// Whether no cancel has happened since the sign-in started.
    pub fn is_current(&self) -> bool {
        self.guards.generation(self.space_id, &self.server_id) == self.generation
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

    #[test]
    fn shared_guards_are_one_registry() {
        let space = Uuid::new_v4();
        let ticket = RegistrationGuards::shared().ticket(space, "srv");
        RegistrationGuards::shared().bump(space, "srv");
        assert!(!ticket.is_current());
    }
}
