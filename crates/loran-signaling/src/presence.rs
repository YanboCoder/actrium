//! Presence subscription management module
//!
//! Responsible for managing the subscription and notification mechanism
//! for Actr online events
//!
//! # Features
//! - Subscribe to online events for a specific ActrType
//! - Unsubscribe
//! - Notify all subscribers when a new Actr registers
//!
//! # Usage example
//! ```ignore
//! use signaling::presence::PresenceManager;
//! use actr_protocol::{ActrId, ActrType};
//!
//! let mut manager = PresenceManager::new();
//!
//! let actr_a_id = ActrId { /* ... */ };
//! let actr_a_type = ActrType { /* ... */ };
//! let user_service_type = ActrType {
//!     publisher: "acme".to_string(),
//!     name: "user-service".to_string(),
//!     version: "1.0.0".to_string(),
//! };
//!
//! // Actr A subscribes to online events for the user-service type
//! manager.subscribe(actr_a_id, actr_a_type, user_service_type.clone());
//!
//! // When a new user-service instance registers
//! let subscribers = manager.get_subscribers(&actr_a_id.realm, &user_service_type);
//! // Push ActrUpEvent to subscribers
//! ```

use actr_protocol::{ActrId, ActrType};
use platform::RealmError;
use platform::realm::acl::ActrAcl;
use std::collections::{HashMap, HashSet};

/// Presence subscription manager
///
/// Partitioned by Realm: an Actr subscribes to a type within its own Realm
/// and is only told about Actrs of that Realm.
#[derive(Debug, Default)]
pub struct PresenceManager {
    /// Subscription map: (realm, target_type) -> Vec<(subscriber_actr_id, subscriber_type)>
    ///
    /// Key: the subscriber's Realm and the subscribed service type (ActrType)
    /// Value: list of Actrs subscribed to that type, with their verified types
    subscriptions: HashMap<(String, ActrType), Vec<(ActrId, ActrType)>>,
    /// Realms retired while this process runs; nobody subscribes in them again
    retired: HashSet<String>,
}

impl PresenceManager {
    /// Create a new PresenceManager
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribe to Actr online events for a specific type
    ///
    /// # Arguments
    /// - `subscriber`: the subscriber's ActrId
    /// - `subscriber_type`: the subscriber's verified Actr type
    /// - `target_type`: the service type to subscribe to
    ///
    /// # Example
    /// ```ignore
    /// manager.subscribe(client_actr_id, client_actr_type, user_service_type);
    /// ```
    pub fn subscribe(
        &mut self,
        subscriber: ActrId,
        subscriber_type: ActrType,
        target_type: ActrType,
    ) {
        if self.retired.contains(&subscriber.realm) {
            platform::recording::warn!(
                "Actr {} not subscribed: its Realm is retired",
                subscriber.to_string_repr()
            );
            return;
        }
        platform::recording::info!(
            "Actr {} subscribed to {}/{} online events",
            subscriber.to_string_repr(),
            target_type.publisher,
            target_type.name
        );

        let subscribers = self
            .subscriptions
            .entry((subscriber.realm.clone(), target_type))
            .or_default();

        // Avoid duplicate subscriptions
        if !subscribers.iter().any(|(id, _)| id == &subscriber) {
            subscribers.push((subscriber, subscriber_type));
            platform::recording::debug!(
                "Subscription successful, current subscriber count: {}",
                subscribers.len()
            );
        } else {
            platform::recording::warn!(
                "Actr {} has already subscribed to this type",
                subscriber.to_string_repr()
            );
        }
    }

    /// Unsubscribe from Actr online events for a specific type
    ///
    /// # Arguments
    /// - `subscriber`: the subscriber's ActrId
    /// - `target_type`: the service type to unsubscribe from
    ///
    /// # Returns
    /// - `true`: successfully unsubscribed
    /// - `false`: subscription does not exist
    pub fn unsubscribe(&mut self, subscriber: &ActrId, target_type: &ActrType) -> bool {
        platform::recording::info!(
            "Actr {} unsubscribed from {}/{} online events",
            subscriber.to_string_repr(),
            target_type.publisher,
            target_type.name
        );

        let key = (subscriber.realm.clone(), target_type.clone());
        if let Some(subscribers) = self.subscriptions.get_mut(&key) {
            let original_len = subscribers.len();
            subscribers.retain(|(id, _)| id != subscriber);

            let removed = subscribers.len() < original_len;
            if removed {
                platform::recording::debug!(
                    "Unsubscribe successful, remaining subscriber count: {}",
                    subscribers.len()
                );

                // If no subscribers remain, remove the entire entry
                if subscribers.is_empty() {
                    self.subscriptions.remove(&key);
                    platform::recording::debug!(
                        "No subscribers left for this type, removing subscription entry"
                    );
                }
            } else {
                platform::recording::warn!(
                    "Actr {} has not subscribed to this type",
                    subscriber.to_string_repr()
                );
            }

            removed
        } else {
            platform::recording::warn!(
                "Type {}/{} has no subscriptions",
                target_type.publisher,
                target_type.name
            );
            false
        }
    }

    /// Unsubscribe a specific Actr from all subscriptions
    ///
    /// Used for cleanup when an Actr goes offline or disconnects
    ///
    /// # Arguments
    /// - `subscriber`: the subscriber's ActrId
    ///
    /// # Returns
    /// The number of subscriptions removed
    pub fn unsubscribe_all(&mut self, subscriber: &ActrId) -> usize {
        platform::recording::info!(
            "Clearing all subscriptions for Actr {}",
            subscriber.to_string_repr()
        );

        let mut removed_count = 0;

        // Remove this subscriber from all subscription lists
        self.subscriptions.retain(|_key, subscribers| {
            let original_len = subscribers.len();
            subscribers.retain(|(id, _)| id != subscriber);
            removed_count += original_len - subscribers.len();

            // If the list is empty, return false to remove the entry
            !subscribers.is_empty()
        });

        if removed_count > 0 {
            platform::recording::info!("Cleared {} subscriptions", removed_count);
        }

        removed_count
    }

    /// Drop a retired Realm's subscriptions and refuse new ones
    pub fn retire_realm(&mut self, realm: &str) {
        self.retired.insert(realm.to_string());
        self.subscriptions
            .retain(|(subscribed_realm, _), _| subscribed_realm != realm);
    }

    /// Get all Actrs of a Realm subscribed to a specific type
    ///
    /// # Arguments
    /// - `realm`: the Realm
    /// - `target_type`: the service type
    ///
    /// # Returns
    /// A list of subscriber ActrIds (references)
    ///
    /// # Usage
    /// When a new target_type instance registers, use this method to get
    /// all subscribers that need to be notified
    pub fn get_subscribers(&self, realm: &str, target_type: &ActrType) -> Vec<&ActrId> {
        self.subscriptions
            .get(&(realm.to_string(), target_type.clone()))
            .map(|subscribers| subscribers.iter().map(|(id, _)| id).collect())
            .unwrap_or_default()
    }

    /// Get subscription statistics
    ///
    /// # Returns
    /// (number of subscribed service types, total subscriber count)
    pub fn stats(&self) -> (usize, usize) {
        let type_count = self.subscriptions.len();
        let subscriber_count: usize = self
            .subscriptions
            .values()
            .map(|subscribers| subscribers.len())
            .sum();

        (type_count, subscriber_count)
    }

    /// Check if a specific Actr is subscribed to a type
    pub fn is_subscribed(&self, subscriber: &ActrId, target_type: &ActrType) -> bool {
        self.subscriptions
            .get(&(subscriber.realm.clone(), target_type.clone()))
            .map(|subscribers| subscribers.iter().any(|(id, _)| id == subscriber))
            .unwrap_or(false)
    }

    /// Get subscribers with ACL filtering
    ///
    /// Returns only subscribers of the target actr's Realm that are allowed
    /// to discover it based on ACL rules
    ///
    /// # Arguments
    ///
    /// - `target_actr_id`: The actr that came online
    /// - `target_type`: Its verified Actr type
    ///
    /// # Returns
    ///
    /// List of subscriber ActrIds that passed ACL checks
    pub async fn get_subscribers_with_acl(
        &self,
        target_actr_id: &ActrId,
        target_type: &ActrType,
    ) -> Vec<ActrId> {
        let subscribers = self
            .subscriptions
            .get(&(target_actr_id.realm.clone(), target_type.clone()))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let total_count = subscribers.len(); // Save count before moving

        let mut allowed_subscribers = Vec::new();

        for (subscriber_id, subscriber_type) in subscribers {
            // ACL check: can subscriber discover target?
            match Self::check_discovery_acl(
                subscriber_id,
                subscriber_type,
                target_actr_id,
                target_type,
            )
            .await
            {
                Ok(true) => {
                    allowed_subscribers.push(subscriber_id.clone());
                }
                Ok(false) => {
                    platform::recording::debug!(
                        "ACL denied discovery notification: subscriber={}, target={}",
                        subscriber_id.to_string_repr(),
                        target_actr_id.to_string_repr()
                    );
                }
                Err(e) => {
                    platform::recording::warn!(
                        "ACL check failed, denying notification: subscriber={}, target={}, error={}",
                        subscriber_id.to_string_repr(),
                        target_actr_id.to_string_repr(),
                        e
                    );
                }
            }
        }

        platform::recording::info!(
            "ACL filtering completed for presence notification: target_type={:?}, total_subscribers={}, allowed_subscribers={}",
            target_type,
            total_count,
            allowed_subscribers.len()
        );

        allowed_subscribers
    }

    /// Check if discovery is allowed between two actrs based on ACL rules
    ///
    /// # Arguments
    ///
    /// - `from_actr` / `from_type`: Subscriber actr ID and its type
    /// - `to_actr` / `to_type`: Target actr ID and its type
    ///
    /// # Returns
    ///
    /// Returns true if discovery is allowed based on ACL rules
    async fn check_discovery_acl(
        from_actr: &ActrId,
        from_type: &ActrType,
        to_actr: &ActrId,
        to_type: &ActrType,
    ) -> Result<bool, RealmError> {
        ActrAcl::can_discover_actr(
            &from_actr.realm,
            &from_type.to_string_repr(),
            to_actr,
            &to_type.to_string_repr(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_actr_id(serial: u64) -> ActrId {
        ActrId {
            serial_number: serial,
            realm: "test@example.com".to_string(),
        }
    }

    fn create_test_actr_type(name: &str) -> ActrType {
        ActrType {
            publisher: "test".to_string(),
            name: name.to_string(),
            version: "1.0.0".to_string(),
        }
    }

    #[test]
    fn test_subscribe_and_get_subscribers() {
        let mut manager = PresenceManager::new();
        let actr1 = create_test_actr_id(1);
        let actr2 = create_test_actr_id(2);
        let target_type = create_test_actr_type("user-service");

        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            target_type.clone(),
        );
        manager.subscribe(
            actr2.clone(),
            create_test_actr_type("test-actr"),
            target_type.clone(),
        );

        let subscribers = manager.get_subscribers("test@example.com", &target_type);
        assert_eq!(subscribers.len(), 2);
    }

    #[test]
    fn test_unsubscribe() {
        let mut manager = PresenceManager::new();
        let actr1 = create_test_actr_id(1);
        let target_type = create_test_actr_type("user-service");

        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            target_type.clone(),
        );
        assert!(manager.unsubscribe(&actr1, &target_type));

        let subscribers = manager.get_subscribers("test@example.com", &target_type);
        assert_eq!(subscribers.len(), 0);
    }

    #[test]
    fn test_unsubscribe_all() {
        let mut manager = PresenceManager::new();
        let actr1 = create_test_actr_id(1);
        let type1 = create_test_actr_type("user-service");
        let type2 = create_test_actr_type("order-service");

        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            type1.clone(),
        );
        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            type2.clone(),
        );

        let removed = manager.unsubscribe_all(&actr1);
        assert_eq!(removed, 2);

        assert_eq!(manager.get_subscribers("test@example.com", &type1).len(), 0);
        assert_eq!(manager.get_subscribers("test@example.com", &type2).len(), 0);
    }

    #[test]
    fn test_duplicate_subscription() {
        let mut manager = PresenceManager::new();
        let actr1 = create_test_actr_id(1);
        let target_type = create_test_actr_type("user-service");

        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            target_type.clone(),
        );
        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            target_type.clone(),
        ); // duplicate subscription

        let subscribers = manager.get_subscribers("test@example.com", &target_type);
        assert_eq!(subscribers.len(), 1); // should only have one
    }

    #[test]
    fn test_stats() {
        let mut manager = PresenceManager::new();
        let actr1 = create_test_actr_id(1);
        let actr2 = create_test_actr_id(2);
        let type1 = create_test_actr_type("user-service");
        let type2 = create_test_actr_type("order-service");

        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            type1.clone(),
        );
        manager.subscribe(
            actr2.clone(),
            create_test_actr_type("test-actr"),
            type1.clone(),
        );
        manager.subscribe(
            actr1.clone(),
            create_test_actr_type("test-actr"),
            type2.clone(),
        );

        let (type_count, subscriber_count) = manager.stats();
        assert_eq!(type_count, 2); // 2 types
        assert_eq!(subscriber_count, 3); // 3 subscriptions
    }

    #[test]
    fn subscriptions_stay_within_the_subscribers_realm() {
        let mut manager = PresenceManager::new();
        let target_type = create_test_actr_type("user-service");
        // Same serial and type, two Realms.
        let a = create_test_actr_id(1);
        let b = ActrId {
            realm: "other@example.com".to_string(),
            serial_number: 1,
        };
        manager.subscribe(
            a.clone(),
            create_test_actr_type("test-actr"),
            target_type.clone(),
        );

        assert_eq!(manager.get_subscribers(&a.realm, &target_type), vec![&a]);
        assert!(manager.get_subscribers(&b.realm, &target_type).is_empty());
        assert!(manager.is_subscribed(&a, &target_type));
        assert!(!manager.is_subscribed(&b, &target_type));
        assert!(!manager.unsubscribe(&b, &target_type));
        assert!(manager.is_subscribed(&a, &target_type));
    }
}
