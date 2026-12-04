//! Realms and Actrs whose TURN credentials are refused.
//!
//! TURN authentication is synchronous and has no database access, so it
//! consults these in-memory sets: the Realms that are not served (pending,
//! suspended, expired or retired) and the disabled Actrs (revoked, or bound
//! to a revoked Realm client key). They are loaded from the database,
//! updated as soon as a Realm or Actr change is announced, and reloaded
//! every [`RELOAD_INTERVAL`] because expiry is not announced.
//! [`InactiveRealms::deactivated`] wakes when a Realm or Actr joins a set,
//! so the TURN service can close their allocations.

use actr_protocol::ActrId;
use platform::realm::Realm;
use platform::realm::membership::{actr_disabled, disabled_actrs};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

/// How often the whole set is reloaded
pub const RELOAD_INTERVAL: Duration = Duration::from_secs(10);

/// Stops [`InactiveRealms::watch`] when dropped
#[derive(Debug)]
pub struct WatchGuard(JoinHandle<()>);

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The Realms that are not served and the disabled Actrs; empty until
/// [`InactiveRealms::watch`].
#[derive(Debug, Clone, Default)]
pub struct InactiveRealms {
    realms: Arc<RwLock<HashSet<String>>>,
    /// Text form of the disabled ActrIds.
    actrs: Arc<RwLock<HashSet<String>>>,
    bindings: Arc<RwLock<HashMap<String, String>>>,
    deactivated: Arc<Notify>,
}

impl InactiveRealms {
    /// Unknown identities fail closed, as do credentials from a previous
    /// device after an Actr moves to another client key.
    pub fn matches_binding(&self, actr_id: &str, client_key: &str) -> bool {
        self.bindings
            .read()
            .expect("TURN bindings poisoned")
            .get(actr_id)
            .is_some_and(|current| current == client_key)
    }

    /// Whether credentials of `realm` are refused
    pub fn contains(&self, realm: &str) -> bool {
        self.realms
            .read()
            .expect("inactive realms poisoned")
            .contains(realm)
    }

    /// Whether credentials of the Actr `actr_id` (text form) are refused
    pub fn contains_actr(&self, actr_id: &str) -> bool {
        self.actrs
            .read()
            .expect("inactive actrs poisoned")
            .contains(actr_id)
    }

    /// Wait until a Realm or Actr becomes inactive (returns at once if one
    /// did since the last call).
    pub async fn deactivated(&self) {
        self.deactivated.notified().await;
    }

    /// Load the sets now, then keep them current in a background task that
    /// stops when the returned guard is dropped.
    pub async fn watch(&self) -> WatchGuard {
        let mut changes = platform::realm::changes::subscribe();
        let mut actr_changes = platform::realm::changes::subscribe_actrs();
        self.reload_all().await;
        let this = self.clone();
        WatchGuard(tokio::spawn(async move {
            let mut reload = tokio::time::interval(RELOAD_INTERVAL);
            loop {
                tokio::select! {
                    _ = reload.tick() => this.reload_all().await,
                    change = changes.recv() => match change {
                        Ok(realm) => this.reload(&realm).await,
                        Err(RecvError::Lagged(_)) => this.reload_all().await,
                        Err(RecvError::Closed) => break,
                    },
                    change = actr_changes.recv() => match change {
                        Ok(actr) => this.reload_actr(&actr).await,
                        Err(RecvError::Lagged(_)) => this.reload_all().await,
                        Err(RecvError::Closed) => break,
                    },
                }
            }
        }))
    }

    async fn reload_all(&self) {
        self.reload_bindings().await;
        match Realm::get_all().await {
            Ok(realms) => {
                let inactive: HashSet<String> = realms
                    .into_iter()
                    .filter(|realm| !realm.is_active())
                    .map(|realm| realm.name)
                    .collect();
                self.replace(&self.realms, inactive);
            }
            Err(e) => platform::recording::warn!("Failed to load Realm states for TURN: {}", e),
        }
        match disabled_actrs().await {
            Ok(actrs) => {
                let disabled = actrs.iter().map(ActrId::to_string_repr).collect();
                self.replace(&self.actrs, disabled);
            }
            Err(e) => platform::recording::warn!("Failed to load disabled Actrs for TURN: {}", e),
        }
    }

    fn replace(&self, set: &RwLock<HashSet<String>>, entries: HashSet<String>) {
        let mut current = set.write().expect("inactive set poisoned");
        let deactivated = !entries.is_subset(&current);
        *current = entries;
        if deactivated {
            self.deactivated.notify_one();
        }
    }

    fn update(&self, set: &RwLock<HashSet<String>>, entry: &str, inactive: bool) {
        let mut current = set.write().expect("inactive set poisoned");
        if inactive {
            if current.insert(entry.to_string()) {
                self.deactivated.notify_one();
            }
        } else {
            current.remove(entry);
        }
    }

    async fn reload(&self, name: &str) {
        match Realm::get(name).await {
            Ok(realm) => self.update(
                &self.realms,
                name,
                realm.is_some_and(|realm| !realm.is_active()),
            ),
            Err(e) => platform::recording::warn!("Failed to load Realm {} for TURN: {}", name, e),
        }
    }

    async fn reload_actr(&self, actr: &ActrId) {
        // Publish the new binding before clearing an Actr's disabled flag.
        self.reload_bindings().await;
        match actr_disabled(actr).await {
            Ok(disabled) => self.update(&self.actrs, &actr.to_string_repr(), disabled),
            Err(e) => platform::recording::warn!(
                "Failed to load Actr {} for TURN: {}",
                actr.to_string_repr(),
                e
            ),
        }
    }

    async fn reload_bindings(&self) {
        match platform::realm::membership::turn_actr_bindings().await {
            Ok(bindings) => {
                let next: HashMap<_, _> = bindings
                    .into_iter()
                    .map(|(actr, key)| (actr.to_string_repr(), key))
                    .collect();
                let mut current = self.bindings.write().expect("TURN bindings poisoned");
                let changed = current
                    .iter()
                    .any(|(actr, key)| next.get(actr) != Some(key));
                *current = next;
                if changed {
                    self.deactivated.notify_one();
                }
            }
            Err(error) => {
                // Do not keep accepting a stale authorization snapshot.
                self.bindings
                    .write()
                    .expect("TURN bindings poisoned")
                    .clear();
                self.deactivated.notify_one();
                platform::recording::warn!("Failed to load TURN Actr bindings: {error}");
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn actrs_for_test_resume(&self, actr: &str) {
        self.update(&self.actrs, actr, false);
    }

    /// Install an authorized binding in a deterministic test fixture.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn bind_actr(&self, actr: &str, client_key: &str) {
        self.bindings
            .write()
            .unwrap()
            .insert(actr.to_string(), client_key.to_string());
    }

    #[cfg(test)]
    pub(crate) fn insert(&self, realm: &str) {
        self.update(&self.realms, realm, true);
    }

    #[cfg(test)]
    pub(crate) fn insert_actr(&self, actr_id: &str) {
        self.update(&self.actrs, actr_id, true);
    }
}
