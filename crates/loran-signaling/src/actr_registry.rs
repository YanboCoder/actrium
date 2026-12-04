//! Actr registry implementation
//!
//! Responsible for managing all registered services and providing service discovery
//!
//! ## Persistence strategy
//!
//! - **In-memory HashMap**: primary store, fast lookups
//! - **SQLite cache**: optional, used for restart recovery
//! - **Background writes**: non-blocking, async writes to the database

use actr_protocol::{ActrId, ActrType};
use platform::RealmError;
use platform::realm::acl::ActrAcl;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::actr_registry_storage::ActrRegistryStorage;

/// Service expiry threshold (seconds) - a service is considered expired if no heartbeat is received within this time
pub const SERVICE_EXPIRY_THRESHOLD_SECS: u64 = 60;

/// Cleanup task execution interval (seconds)
pub const CLEANUP_INTERVAL_SECS: u64 = 30;

/// Service capability description
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceCapabilities {
    /// Maximum concurrent requests
    pub max_concurrent_requests: Option<u32>,
    /// Supported version range
    pub version_range: Option<String>,
    /// Region
    pub region: Option<String>,
    /// Custom tags
    pub tags: Option<HashMap<String, String>>,
}

/// Service status
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ServiceStatus {
    Available,
    Busy,
    Maintenance,
    Unavailable,
}

/// Service info
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceInfo {
    pub actr_id: ActrId,
    /// Actr type from the verified credential claims
    pub actr_type: ActrType,
    pub service_name: String,
    pub message_types: Vec<String>,
    pub capabilities: Option<ServiceCapabilities>,
    pub status: ServiceStatus,
    pub last_heartbeat_time_secs: u64, // Unix timestamp

    // New field: protocol spec
    /// Service protocol spec (includes fingerprint, protobufs, tags, etc.)
    #[serde(skip)]
    pub service_spec: Option<actr_protocol::ServiceSpec>,

    // New field: access control list
    /// ACL rules
    #[serde(skip)]
    pub acl: Option<actr_protocol::Acl>,

    // New field: load metrics (from Ping messages)
    /// Service availability state (protobuf enum ServiceAvailabilityState, stored as i32)
    /// FULL=0, DEGRADED=1, OVERLOADED=2, UNAVAILABLE=3
    pub service_availability_state: Option<i32>,
    /// Remaining processing capacity (0.0 ~ 1.0)
    pub power_reserve: Option<f32>,
    /// Message backlog (0.0 ~ 1.0)
    pub mailbox_backlog: Option<f32>,

    // New field: dependency health state (protobuf enum, stored as i32)
    /// Worst dependency health state (aggregated across multiple dependencies, worst-case first strategy)
    /// protobuf enum ServiceDependencyState: HEALTHY=0, WARNING=1, BROKEN=2
    pub worst_dependency_health_state: Option<i32>,

    // New field: complex metrics for load-balancing sort
    /// Geographic location (region + lat/long)
    pub geo_location: Option<ServiceLocation>,
    /// Whether the client fingerprint matches exactly (marked by LoadBalancer)
    #[serde(skip)]
    pub is_exact_match: bool,
    /// Sticky client ID list (session affinity, obtained from Ping messages)
    pub sticky_client_ids: Vec<String>,

    // WebSocket direct connection address
    /// The WebSocket server address currently open for this service (e.g. "ws://192.168.1.10:9100").
    /// Comes from the `RegisterRequest::ws_address` field at registration time.
    /// `None` means this service does not support WebSocket direct connection.
    #[serde(default)]
    pub ws_address: Option<String>,

    /// Whether this entry was restored from SQLite persistence (loaded via restore_from_storage on loran restart).
    ///
    /// When marked as true, this entry is a "preliminary candidate": it waits for the service process
    /// to re-establish a WebSocket connection and call `register_service_full()` to complete confirmation.
    /// If a new active registration arrives under the same service_name, the preliminary candidate
    /// will be cleared to prevent ghost candidates from affecting routing decisions.
    #[serde(default)]
    pub is_restored_from_storage: bool,
}

/// Service geographic location
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceLocation {
    /// Geographic region (e.g. "us-west", "cn-beijing")
    pub region: String,
    /// Longitude (optional)
    pub longitude: Option<f64>,
    /// Latitude (optional)
    pub latitude: Option<f64>,
}

/// Service requirement description
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceRequirements {
    /// Minimum version requirement
    pub min_version: Option<String>,
    /// Preferred regions
    pub preferred_regions: Option<Vec<String>>,
    /// Required tags
    pub required_tags: Option<HashMap<String, String>>,
}

/// Service performance metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceMetrics {
    /// Current active connection count
    pub active_connections: u32,
    /// Average response time (milliseconds)
    pub avg_response_time_ms: f64,
    /// Error rate
    pub error_rate: f64,
}

/// One Realm's services and their indexes
#[derive(Debug, Default)]
struct Partition {
    /// Service map: service_name -> list of service instances
    services: HashMap<String, Vec<ServiceInfo>>,
    /// Message type index: message_type -> list of service names
    message_type_index: HashMap<String, Vec<String>>,
    /// Actr ID index: actr_id -> list of services
    actr_index: HashMap<ActrId, Vec<String>>,
}

impl Partition {
    /// Rebuild the secondary indexes for one service name after replacing instances.
    fn rebuild_indexes_for_service(&mut self, service_name: &str) {
        let mut actr_ids = Vec::new();
        let mut message_types = Vec::new();

        if let Some(services) = self.services.get(service_name) {
            for service in services {
                if !actr_ids.contains(&service.actr_id) {
                    actr_ids.push(service.actr_id.clone());
                }
                for message_type in &service.message_types {
                    if !message_types.contains(message_type) {
                        message_types.push(message_type.clone());
                    }
                }
            }
        }

        self.message_type_index.retain(|_, service_names| {
            service_names.retain(|name| name != service_name);
            !service_names.is_empty()
        });
        for message_type in message_types {
            self.message_type_index
                .entry(message_type)
                .or_default()
                .push(service_name.to_string());
        }

        self.actr_index.retain(|_, service_names| {
            service_names.retain(|name| name != service_name);
            !service_names.is_empty()
        });
        for actr_id in actr_ids {
            self.actr_index
                .entry(actr_id)
                .or_default()
                .push(service_name.to_string());
        }
    }

    /// The first service instance registered by an Actr
    fn find(&self, actr_id: &ActrId) -> Option<&ServiceInfo> {
        let service_name = self.actr_index.get(actr_id)?.first()?;
        self.services
            .get(service_name)?
            .iter()
            .find(|s| &s.actr_id == actr_id)
    }

    /// All available service instances
    fn available(&self) -> impl Iterator<Item = &ServiceInfo> {
        self.services
            .values()
            .flatten()
            .filter(|s| s.status == ServiceStatus::Available)
    }

    /// Remove one service instance from memory
    fn remove(&mut self, actr_id: &ActrId, service_name: &str) -> Result<(), String> {
        // Remove from service map
        if let Some(services) = self.services.get_mut(service_name) {
            let original_len = services.len();
            services.retain(|s| s.actr_id != *actr_id);

            if services.len() == original_len {
                return Err(format!(
                    "Service instance to unregister not found: {} (Actr {})",
                    service_name, actr_id.serial_number
                ));
            }

            // If this is the last instance, clean up the message type index
            if services.is_empty() {
                self.services.remove(service_name);

                // Remove from message type index
                self.message_type_index.retain(|_, service_names| {
                    service_names.retain(|name| name != service_name);
                    !service_names.is_empty()
                });
            }
        }

        // Remove from Actr index
        if let Some(actr_services) = self.actr_index.get_mut(actr_id) {
            actr_services.retain(|name| name != service_name);

            if actr_services.is_empty() {
                self.actr_index.remove(actr_id);
            }
        }

        Ok(())
    }
}

/// Actr registry
///
/// Partitioned by Realm: every lookup happens within one Realm's partition,
/// so Actrs of different Realms never see each other, even with the same
/// Actr type and serial number.
#[derive(Debug, Default)]
pub struct ActrRegistry {
    /// Realm name -> that Realm's services
    realms: HashMap<String, Partition>,
    /// Realms retired while this process runs; nothing registers in them again
    retired: HashSet<String>,
    /// SQLite persistence cache (optional)
    storage: Option<Arc<ActrRegistryStorage>>,
}

impl ActrRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn realm_mut(&mut self, realm: &str) -> &mut Partition {
        self.realms.entry(realm.to_string()).or_default()
    }

    /// Drop a retired Realm's services and refuse new ones. Returns the
    /// storage so the caller can delete the Realm's cached rows without
    /// holding the registry lock.
    pub fn retire_realm(&mut self, realm: &str) -> Option<Arc<ActrRegistryStorage>> {
        self.retired.insert(realm.to_string());
        self.realms.remove(realm);
        self.storage.clone()
    }

    /// Whether `realm` was retired while this process runs
    pub fn is_retired(&self, realm: &str) -> bool {
        self.retired.contains(realm)
    }

    /// The Realms that have services here
    pub fn realm_names(&self) -> Vec<String> {
        self.realms.keys().cloned().collect()
    }

    /// Set persistence storage (called at startup)
    pub fn set_storage(&mut self, storage: Arc<ActrRegistryStorage>) {
        platform::recording::info!("ActrRegistry enabling SQLite persistence cache");
        self.storage = Some(storage);
    }

    /// Restore service list from storage (called at startup)
    pub async fn restore_from_storage(&mut self) -> Result<usize, String> {
        let storage = match &self.storage {
            Some(s) => s.clone(),
            None => {
                platform::recording::warn!("No storage configured, skipping recovery");
                return Ok(0);
            }
        };

        match storage.load_all_services().await {
            Ok(services) => {
                let count = services.len();
                platform::recording::info!("Restored {} services from cache", count);

                // Load services into memory, mark as storage-restored (awaiting WebSocket reconnect confirmation)
                for mut service in services {
                    service.is_restored_from_storage = true;
                    let actr_id = service.actr_id.clone();
                    let service_name = service.service_name.clone();
                    let message_types = service.message_types.clone();
                    let partition = self.realm_mut(&actr_id.realm);

                    // Add to service map
                    partition
                        .services
                        .entry(service_name.clone())
                        .or_default()
                        .push(service);

                    // Update message type index
                    for message_type in &message_types {
                        partition
                            .message_type_index
                            .entry(message_type.clone())
                            .or_default()
                            .push(service_name.clone());
                    }

                    // Update Actr index
                    partition
                        .actr_index
                        .entry(actr_id)
                        .or_default()
                        .push(service_name);
                }

                Ok(count)
            }
            Err(e) => {
                platform::recording::error!("Failed to restore services from cache: {}", e);
                Err(format!("Recovery failed: {e}"))
            }
        }
    }

    /// Register service (full version, supports ServiceSpec and ACL)
    #[allow(clippy::too_many_arguments)]
    pub fn register_service_full(
        &mut self,
        actr_id: ActrId,
        actr_type: ActrType,
        service_name: String,
        message_types: Vec<String>,
        capabilities: Option<ServiceCapabilities>,
        service_spec: Option<actr_protocol::ServiceSpec>,
        acl: Option<actr_protocol::Acl>,
        ws_address: Option<String>,
    ) -> Result<(), String> {
        if self.is_retired(&actr_id.realm) {
            return Err(format!("Realm {} is retired", actr_id.realm));
        }
        platform::recording::info!(
            "Register service: {} (Actr {}), has_spec={}, has_acl={}, ws_address={:?}",
            service_name,
            actr_id.to_string_repr(),
            service_spec.is_some(),
            acl.is_some(),
            ws_address
        );

        let service_info = ServiceInfo {
            actr_id: actr_id.clone(),
            actr_type,
            service_name: service_name.clone(),
            message_types: message_types.clone(),
            capabilities,
            status: ServiceStatus::Available,
            last_heartbeat_time_secs: current_timestamp(),
            service_spec,
            acl,
            service_availability_state: None,
            power_reserve: None,
            mailbox_backlog: None,
            worst_dependency_health_state: None,
            geo_location: None,
            is_exact_match: false,
            sticky_client_ids: Vec::new(),
            ws_address,
            is_restored_from_storage: false,
        };

        // Async write to SQLite cache (background task, non-blocking)
        if let Some(storage) = self.storage.clone() {
            let service_to_save = service_info.clone();
            tokio::spawn(async move {
                if let Err(e) = storage.save_service(&service_to_save).await {
                    platform::recording::error!("Failed to save service to cache: {}", e);
                }
            });
        }

        // Add to the Realm's service map. Clear storage-restored ghost candidates and replace
        // the same Actr's existing registration for the same service. Other active Actr
        // instances are retained to support horizontal scaling.
        let partition = self.realm_mut(&actr_id.realm);
        let entry = partition.services.entry(service_name.clone()).or_default();
        let ghost_actr_ids: Vec<ActrId> = entry
            .iter()
            .filter(|s| s.is_restored_from_storage)
            .map(|s| s.actr_id.clone())
            .collect();
        entry.retain(|s| !s.is_restored_from_storage && s.actr_id != actr_id);
        entry.push(service_info);

        for ghost_id in &ghost_actr_ids {
            platform::recording::info!(
                "Cleared storage-restored ghost candidate: service={}, actr={}",
                service_name,
                ghost_id.to_string_repr()
            );
        }

        partition.rebuild_indexes_for_service(&service_name);

        Ok(())
    }

    /// Register service (simplified version, backward compatible)
    pub fn register_service(
        &mut self,
        actr_id: ActrId,
        actr_type: ActrType,
        service_name: String,
        message_types: Vec<String>,
        capabilities: Option<ServiceCapabilities>,
    ) -> Result<(), String> {
        self.register_service_full(
            actr_id,
            actr_type,
            service_name,
            message_types,
            capabilities,
            None,
            None,
            None,
        )
    }

    /// Update service load metrics (from Ping messages)
    pub fn update_load_metrics(
        &mut self,
        actr_id: &ActrId,
        service_availability_state: i32, // ServiceAvailabilityState as i32
        power_reserve: f32,
        mailbox_backlog: f32,
    ) -> Result<(), String> {
        platform::recording::debug!(
            "Update Actr {} load metrics: service_availability_state={}, power={:.2}, backlog={:.2}",
            actr_id.to_string_repr(),
            service_availability_state,
            power_reserve,
            mailbox_backlog
        );

        let storage = self.storage.clone();
        let Some(partition) = self.realms.get_mut(&actr_id.realm) else {
            return Err(format!(
                "No service registration found for Actr {}",
                actr_id.serial_number
            ));
        };

        // Find all services for this Actr
        if let Some(service_names) = partition.actr_index.get(actr_id) {
            for service_name in service_names {
                if let Some(services) = partition.services.get_mut(service_name) {
                    for service in services {
                        if service.actr_id == *actr_id {
                            service.service_availability_state = Some(service_availability_state);
                            service.power_reserve = Some(power_reserve);
                            service.mailbox_backlog = Some(mailbox_backlog);
                            service.last_heartbeat_time_secs = current_timestamp();
                            platform::recording::debug!(
                                "Load metrics updated successfully: {}",
                                service_name
                            );

                            // Async update heartbeat time in SQLite cache (background task, non-blocking)
                            if let Some(storage) = storage.clone() {
                                let actr_id_clone = actr_id.clone();
                                let service_name_clone = service_name.clone();
                                tokio::spawn(async move {
                                    if let Err(e) = storage
                                        .update_heartbeat(&actr_id_clone, &service_name_clone)
                                        .await
                                    {
                                        platform::recording::error!(
                                            "Failed to update cache heartbeat: {}",
                                            e
                                        );
                                    }
                                });
                            }
                        }
                    }
                }
            }
            Ok(())
        } else {
            Err(format!(
                "No service registration found for Actr {}",
                actr_id.serial_number
            ))
        }
    }

    /// Get service's ServiceSpec (for compatibility checking)
    pub fn get_service_spec(&self, actr_id: &ActrId) -> Option<&actr_protocol::ServiceSpec> {
        self.realms
            .get(&actr_id.realm)?
            .find(actr_id)?
            .service_spec
            .as_ref()
    }

    /// Get the registered Actr type of an Actr
    pub fn get_actr_type(&self, actr_id: &ActrId) -> Option<&ActrType> {
        Some(&self.realms.get(&actr_id.realm)?.find(actr_id)?.actr_type)
    }

    /// Get service's ACL (for access control)
    pub fn get_acl(&self, actr_id: &ActrId) -> Option<&actr_protocol::Acl> {
        self.realms.get(&actr_id.realm)?.find(actr_id)?.acl.as_ref()
    }

    /// Get ActrRegistryStorage reference (for querying proto specs during compatibility negotiation)
    pub fn get_storage(&self) -> Option<Arc<ActrRegistryStorage>> {
        self.storage.clone()
    }

    /// Discover a Realm's services by message type
    pub fn discover_by_message_type(&self, realm: &str, message_type: &str) -> Vec<&ServiceInfo> {
        platform::recording::debug!("Discovering services by message type: {}", message_type);

        let Some(partition) = self.realms.get(realm) else {
            return Vec::new();
        };
        if let Some(service_names) = partition.message_type_index.get(message_type) {
            let mut services = Vec::new();
            for service_name in service_names {
                if let Some(service_instances) = partition.services.get(service_name) {
                    // Only return available service instances
                    services.extend(
                        service_instances
                            .iter()
                            .filter(|s| s.status == ServiceStatus::Available),
                    );
                }
            }
            services
        } else {
            platform::recording::debug!(
                "No services found supporting message type {}",
                message_type
            );
            Vec::new()
        }
    }

    /// Discover a Realm's services by service name
    pub fn discover_by_service_name(&self, realm: &str, service_name: &str) -> Vec<&ServiceInfo> {
        platform::recording::debug!("Discovering services by name: {}", service_name);

        if let Some(services) = self
            .realms
            .get(realm)
            .and_then(|partition| partition.services.get(service_name))
        {
            services
                .iter()
                .filter(|s| s.status == ServiceStatus::Available)
                .collect()
        } else {
            platform::recording::debug!("Service not found: {}", service_name);
            Vec::new()
        }
    }

    /// Discover a Realm's services by ServiceSpec name (search across all service types)
    pub fn discover_by_spec_name(&self, realm: &str, spec_name: &str) -> Vec<&ServiceInfo> {
        self.realms
            .get(realm)
            .into_iter()
            .flat_map(Partition::available)
            .filter(|s| {
                s.service_spec
                    .as_ref()
                    .is_some_and(|spec| spec.name == spec_name)
            })
            .collect()
    }

    /// Discover a Realm's services by requirements
    pub fn discover_by_requirements(
        &self,
        realm: &str,
        requirements: &ServiceRequirements,
    ) -> Vec<&ServiceInfo> {
        platform::recording::debug!("Discovering services by requirements: {:?}", requirements);

        let mut matching_services = Vec::new();

        for service in self
            .realms
            .get(realm)
            .into_iter()
            .flat_map(Partition::available)
        {
            // Check version requirements
            if let (Some(min_version), Some(capabilities)) =
                (&requirements.min_version, &service.capabilities)
                && let Some(version_range) = &capabilities.version_range
            {
                // Simple version comparison; should use semantic versioning in practice
                if version_range < min_version {
                    continue;
                }
            }

            // Check region preference
            if let (Some(preferred_regions), Some(capabilities)) =
                (&requirements.preferred_regions, &service.capabilities)
                && let Some(region) = &capabilities.region
                && !preferred_regions.contains(region)
            {
                continue;
            }

            // Check required tags
            if let (Some(required_tags), Some(capabilities)) =
                (&requirements.required_tags, &service.capabilities)
            {
                if let Some(service_tags) = &capabilities.tags {
                    let mut all_tags_match = true;
                    for (key, value) in required_tags {
                        if service_tags.get(key) != Some(value) {
                            all_tags_match = false;
                            break;
                        }
                    }
                    if !all_tags_match {
                        continue;
                    }
                } else {
                    // Service has no tags but tags are required
                    continue;
                }
            }

            matching_services.push(service);
        }

        matching_services
    }

    /// Update service status
    pub fn update_service_status(
        &mut self,
        actr_id: &ActrId,
        service_name: &str,
        status: ServiceStatus,
        metrics: Option<ServiceMetrics>,
    ) -> Result<(), String> {
        platform::recording::debug!(
            "Update service status: {} (Actr {}) -> {:?}",
            service_name,
            actr_id.to_string_repr(),
            status
        );

        if let Some(services) = self
            .realms
            .get_mut(&actr_id.realm)
            .and_then(|partition| partition.services.get_mut(service_name))
        {
            for service in services {
                if service.actr_id == *actr_id {
                    service.status = status;
                    service.last_heartbeat_time_secs = current_timestamp();

                    if let Some(_metrics) = metrics {
                        // Performance metrics could be stored here; ignored for now
                        platform::recording::debug!("Received service performance metrics data");
                    }

                    return Ok(());
                }
            }
        }

        Err(format!(
            "Service instance not found: {} (Actr {})",
            service_name, actr_id.serial_number
        ))
    }

    /// Unregister service
    pub fn unregister_service(
        &mut self,
        actr_id: &ActrId,
        service_name: &str,
    ) -> Result<(), String> {
        platform::recording::info!(
            "Unregister service: {} (Actr {})",
            service_name,
            actr_id.to_string_repr()
        );

        if let Some(partition) = self.realms.get_mut(&actr_id.realm) {
            partition.remove(actr_id, service_name)?;
        }

        // Async delete from SQLite cache (background task, non-blocking)
        if let Some(storage) = self.storage.clone() {
            let actr_id_clone = actr_id.clone();
            let service_name_owned = service_name.to_string();
            tokio::spawn(async move {
                if let Err(e) = storage
                    .delete_service(&actr_id_clone, &service_name_owned)
                    .await
                {
                    platform::recording::error!("Failed to delete service from cache: {}", e);
                }
            });
        }

        Ok(())
    }

    /// The service names an Actr has registered
    fn service_names(&self, actr_id: &ActrId) -> Vec<String> {
        self.realms
            .get(&actr_id.realm)
            .and_then(|partition| partition.actr_index.get(actr_id))
            .cloned()
            .unwrap_or_default()
    }

    /// Unregister all services for an Actr
    pub fn unregister_actr(&mut self, actr_id: &ActrId) {
        platform::recording::info!(
            "Unregistering all services for Actr {}",
            actr_id.to_string_repr()
        );

        if let Some(service_names) = self
            .realms
            .get_mut(&actr_id.realm)
            .and_then(|partition| partition.actr_index.remove(actr_id))
        {
            for service_name in &service_names {
                let _ = self.unregister_service(actr_id, service_name);
            }
        }
    }

    /// Unregister all services for an Actr, awaiting the storage deletes so
    /// completion means the removal is durable across restart.
    ///
    /// Unlike [`Self::unregister_actr`], the SQLite DELETEs run inline instead
    /// of on a detached task; callers may only acknowledge an unregistration
    /// with `UnregisterOk` after this returns `Ok`.
    pub async fn unregister_actr_durable(&mut self, actr_id: &ActrId) -> Result<(), String> {
        let service_names = self.service_names(actr_id);
        if let Some(storage) = self.storage.clone() {
            for service_name in &service_names {
                storage
                    .delete_service(actr_id, service_name)
                    .await
                    .map_err(|e| {
                        format!("failed to delete service {service_name} from cache: {e}")
                    })?;
            }
        }
        self.unregister_actr_memory_only(actr_id);
        Ok(())
    }

    /// Unregister all services for an Actr from memory only, without deleting the database cache.
    ///
    /// Used for transient offline scenarios such as WebSocket disconnection. Database data is
    /// preserved so the same Actr can restore its service registration via heartbeat after
    /// reconnecting.
    pub fn unregister_actr_memory_only(&mut self, actr_id: &ActrId) {
        platform::recording::info!(
            "Unregistering all services for Actr {} (memory only)",
            actr_id.to_string_repr()
        );

        if let Some(partition) = self.realms.get_mut(&actr_id.realm) {
            for service_name in partition
                .actr_index
                .get(actr_id)
                .cloned()
                .unwrap_or_default()
            {
                // Note: do not delete database data; preserve for later recovery
                let _ = partition.remove(actr_id, &service_name);
            }
        }
    }

    /// Clean up expired services (not updated within the specified time)
    ///
    /// Note: This method only cleans up in-memory services; it does not delete database data.
    /// This allows services to be restored from the database via heartbeat after a 5-60 minute
    /// network outage. Database cleanup is handled by a separate scheduled task (TTL = 1 hour).
    pub fn cleanup_expired_services(&mut self) {
        let current_time = current_timestamp();
        let expiry_threshold = SERVICE_EXPIRY_THRESHOLD_SECS;

        for partition in self.realms.values_mut() {
            let mut services_to_remove = Vec::new();

            for (service_name, services) in &partition.services {
                for service in services {
                    if current_time - service.last_heartbeat_time_secs > expiry_threshold {
                        services_to_remove.push((service.actr_id.clone(), service_name.clone()));
                    }
                }
            }

            for (actr_id, service_name) in services_to_remove {
                platform::recording::warn!(
                    "Cleaning expired service from memory: {} (Actr {}) [database retained for recovery]",
                    service_name,
                    actr_id.to_string_repr()
                );
                // Only clean up memory; do not delete from database
                let _ = partition.remove(&actr_id, &service_name);
            }
        }
    }

    /// Restore service from database (used during heartbeat recovery)
    ///
    /// When a heartbeat is received but the service is not found in memory, attempt to
    /// restore from the database. This typically occurs when the network has been down
    /// for more than 5 minutes (memory cleanup threshold) but less than 1 hour (database TTL).
    ///
    /// # Arguments
    ///
    /// * `actr_id` - The Actr ID to restore
    ///
    /// # Returns
    ///
    /// * `Ok(true)` - Successfully restored at least one service from the database
    /// * `Ok(false)` - No services found in the database for this Actr (possibly expired or never registered)
    /// * `Err(String)` - Error during the recovery process
    pub async fn restore_service_from_storage(&mut self, actr_id: &ActrId) -> Result<bool, String> {
        // Check if a storage backend is available
        let storage = match &self.storage {
            Some(s) => s.clone(),
            None => {
                platform::recording::debug!("No storage backend available for service recovery");
                return Ok(false);
            }
        };

        // Load this Actr's services from the database
        let services = storage
            .load_services_by_actr_id(actr_id)
            .await
            .map_err(|e| format!("Failed to load services from storage: {}", e))?;

        if services.is_empty() {
            platform::recording::debug!(
                "No services found in storage for Actr {}",
                actr_id.to_string_repr()
            );
            return Ok(false);
        }

        platform::recording::info!(
            "🔄 Restoring {} service(s) from storage for Actr {}",
            services.len(),
            actr_id.to_string_repr()
        );

        if self.is_retired(&actr_id.realm) {
            return Ok(false);
        }
        let mut restored_count = 0;
        let partition = self.realm_mut(&actr_id.realm);

        // Re-register each service into memory
        for mut service in services {
            if service.actr_id != *actr_id {
                platform::recording::warn!(
                    "Skipping mismatched cached service for Actr {}: cached Actr {}",
                    actr_id.to_string_repr(),
                    service.actr_id.to_string_repr()
                );
                continue;
            }

            service.is_restored_from_storage = true;

            let service_name = service.service_name.clone();
            let service_entries = partition.services.entry(service_name.clone()).or_default();
            let inserted = if service_entries
                .iter()
                .any(|entry| entry.actr_id == service.actr_id)
            {
                false
            } else {
                service_entries.push(service.clone());
                true
            };

            // The message type index stores service_name; ensure each mapping appears only once.
            let mut message_index_updated = false;
            for message_type in &service.message_types {
                let service_names = partition
                    .message_type_index
                    .entry(message_type.clone())
                    .or_default();
                if !service_names.contains(&service_name) {
                    service_names.push(service_name.clone());
                    message_index_updated = true;
                }
            }

            // Update Actr index
            let actr_services = partition
                .actr_index
                .entry(service.actr_id.clone())
                .or_default();
            let actr_index_updated = if actr_services.contains(&service_name) {
                false
            } else {
                actr_services.push(service_name.clone());
                true
            };

            if !inserted && !message_index_updated && !actr_index_updated {
                platform::recording::debug!(
                    "Service already present in memory for Actr {}: {}",
                    service.actr_id.to_string_repr(),
                    service_name
                );
                continue;
            }

            restored_count += 1;

            platform::recording::info!(
                "  ✅ Restored service: {} (Actr {})",
                service_name,
                service.actr_id.to_string_repr()
            );
        }

        Ok(restored_count > 0)
    }

    /// Get a Realm's service statistics
    pub fn get_service_stats(&self, realm: &str) -> HashMap<String, usize> {
        self.realms
            .get(realm)
            .into_iter()
            .flat_map(|partition| &partition.services)
            .map(|(name, instances)| {
                let available_count = instances
                    .iter()
                    .filter(|s| s.status == ServiceStatus::Available)
                    .count();
                (name.clone(), available_count)
            })
            .collect()
    }

    /// Get a Realm's message type mapping statistics
    pub fn get_message_type_stats(&self, realm: &str) -> HashMap<String, usize> {
        self.realms
            .get(realm)
            .into_iter()
            .flat_map(|partition| &partition.message_type_index)
            .map(|(msg_type, services)| (msg_type.clone(), services.len()))
            .collect()
    }

    /// Get all services of a Realm (for service discovery)
    ///
    /// # Arguments
    /// - `realm`: Realm of the requester
    /// - `publisher`: Optional publisher filter
    ///
    /// # Returns
    /// List of all matching service instances
    pub fn discover_all(&self, realm: &str, publisher: Option<&str>) -> Vec<&ServiceInfo> {
        self.realms
            .get(realm)
            .into_iter()
            .flat_map(Partition::available)
            .filter(|service| publisher.is_none_or(|p| service.actr_type.publisher == p))
            .collect()
    }

    /// Find a Realm's service instances by ActrType (for load-balancing routing)
    ///
    /// # Arguments
    /// - `realm`: Realm of the requester
    /// - `target_type`: Target Actr type
    ///
    /// # Returns
    /// All available service instances matching the type (cloned)
    pub fn find_by_actr_type(&self, realm: &str, target_type: &ActrType) -> Vec<ServiceInfo> {
        self.realms
            .get(realm)
            .into_iter()
            .flat_map(Partition::available)
            // Exact match ActrType (publisher + name + version)
            .filter(|service| &service.actr_type == target_type)
            .cloned()
            .collect()
    }

    /// Discover services by ActrType with ACL filtering
    ///
    /// Returns only services of the requester's Realm that the requester is
    /// allowed to discover based on ACL rules
    ///
    /// # Arguments
    ///
    /// - `requester_id`: Actr requesting discovery
    /// - `requester_type`: Verified Actr type of the requester
    /// - `target_type`: Target service type
    ///
    /// # Returns
    ///
    /// List of ServiceInfo that match the service type and pass ACL check
    pub async fn discover_with_acl(
        &self,
        requester_id: &ActrId,
        requester_type: &ActrType,
        target_type: &ActrType,
    ) -> Result<Vec<ServiceInfo>, RealmError> {
        let all_services = self.find_by_actr_type(&requester_id.realm, target_type);
        let total_count = all_services.len(); // Save count before moving

        let mut allowed_services = Vec::new();

        for service in all_services {
            // Skip self
            if &service.actr_id == requester_id {
                continue;
            }

            // ACL check: can requester discover this service?
            let can_discover = Self::check_discovery_acl(
                requester_id,
                requester_type,
                &service.actr_id,
                &service.actr_type,
            )
            .await?;

            if can_discover {
                allowed_services.push(service);
            } else {
                platform::recording::debug!(
                    "ACL denied service discovery: requester={}, service={}",
                    requester_id.to_string_repr(),
                    service.actr_id.to_string_repr()
                );
            }
        }

        platform::recording::info!(
            "Service discovery completed with ACL filtering: requester={}, target_type={:?}, total_services={}, allowed_services={}",
            requester_id.to_string_repr(),
            target_type,
            total_count,
            allowed_services.len()
        );

        Ok(allowed_services)
    }

    /// Check if discovery is allowed between two actrs based on ACL rules
    ///
    /// # Arguments
    ///
    /// - `from_actr` / `from_type`: Actr requesting discovery and its type
    /// - `to_actr` / `to_type`: Target actr and its type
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

    /// Simulate restore_from_storage scenario: mark all entries under the given service_name as storage-restored.
    ///
    /// Test-only helper for verifying ghost candidate cleanup logic.
    #[cfg(test)]
    pub fn mark_all_as_restored(&mut self, realm: &str, service_name: &str) {
        if let Some(entries) = self
            .realms
            .get_mut(realm)
            .and_then(|partition| partition.services.get_mut(service_name))
        {
            for entry in entries.iter_mut() {
                entry.is_restored_from_storage = true;
            }
        }
    }
}

/// Get current timestamp
fn current_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use actr_protocol::ActrType;
    use platform::realm::Realm as RealmEntity;
    use platform::realm::acl::ActrAcl;
    use platform::storage::db::set_db_path;
    use serial_test::serial;
    use std::path::Path;
    use tokio::sync::OnceCell;

    const TEST_REALM: &str = "test@example.com";

    fn create_test_actr_id(serial: u64) -> ActrId {
        ActrId {
            serial_number: serial,
            realm: TEST_REALM.to_string(),
        }
    }

    fn create_actr_id(serial: u64, realm: &str) -> ActrId {
        ActrId {
            serial_number: serial,
            realm: realm.to_string(),
        }
    }

    fn create_actr_type(publisher: &str, name: &str) -> ActrType {
        ActrType {
            publisher: publisher.to_string(),
            name: name.to_string(),
            version: "1.0.0".to_string(),
        }
    }

    fn test_type() -> ActrType {
        create_actr_type("test", "test")
    }

    async fn setup_test_db() -> anyhow::Result<()> {
        static INIT: OnceCell<()> = OnceCell::const_new();

        INIT.get_or_init(|| async {
            // nextest runs each test in its own process, so a fixed path would be
            // concurrently deleted and rewritten; suffix with the PID to isolate
            // each process's test database.
            let db_dir = std::env::temp_dir().join(format!(
                "loran_signaling_registry_test_db_{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&db_dir).expect("Failed to create signaling test db dir");

            let db_file = db_dir.join("loran.db");
            if db_file.exists() {
                let _ = std::fs::remove_file(&db_file);
            }

            let db_dir_str = db_dir
                .to_str()
                .expect("Failed to convert signaling test db path to string");

            match set_db_path(Path::new(db_dir_str)).await {
                Ok(()) => {}
                Err(e) => {
                    let err_msg = e.to_string();
                    if !err_msg.contains("already initialized")
                        && !err_msg.contains("Database already")
                    {
                        panic!("Failed to initialize signaling test database: {e}");
                    }
                }
            }
        })
        .await;

        Ok(())
    }

    #[test]
    fn test_service_registration() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        let result = registry.register_service(
            actr_id.clone(),
            test_type(),
            "test_service".to_string(),
            vec!["TestMessage".to_string()],
            None,
        );

        assert!(result.is_ok());

        let services = registry.discover_by_message_type(TEST_REALM, "TestMessage");
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].actr_id, actr_id);
    }

    #[test]
    fn test_service_discovery() {
        let mut registry = ActrRegistry::new();
        let actr_id1 = create_test_actr_id(1);
        let actr_id2 = create_test_actr_id(2);

        registry
            .register_service(
                actr_id1,
                test_type(),
                "service1".to_string(),
                vec!["Message1".to_string()],
                None,
            )
            .unwrap();

        registry
            .register_service(
                actr_id2,
                test_type(),
                "service2".to_string(),
                vec!["Message1".to_string(), "Message2".to_string()],
                None,
            )
            .unwrap();

        let services = registry.discover_by_message_type(TEST_REALM, "Message1");
        assert_eq!(services.len(), 2);

        let services = registry.discover_by_message_type(TEST_REALM, "Message2");
        assert_eq!(services.len(), 1);

        let services = registry.discover_by_message_type(TEST_REALM, "Message3");
        assert_eq!(services.len(), 0);
    }

    #[test]
    fn test_service_unregister() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        registry
            .register_service(
                actr_id.clone(),
                test_type(),
                "test_service".to_string(),
                vec!["TestMessage".to_string()],
                None,
            )
            .unwrap();

        // Verify service is registered
        let services = registry.discover_by_message_type(TEST_REALM, "TestMessage");
        assert_eq!(services.len(), 1);

        // Unregister service
        let result = registry.unregister_service(&actr_id, "test_service");
        assert!(result.is_ok());

        // Verify service has been removed
        let services = registry.discover_by_message_type(TEST_REALM, "TestMessage");
        assert_eq!(services.len(), 0);
    }

    #[test]
    fn test_unregister_nonexistent_service() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        // Note: in the current implementation, unregistering a nonexistent service name returns Ok(())
        // Only when the service name exists but the actr_id doesn't match does it return Err
        let result = registry.unregister_service(&actr_id, "nonexistent");
        assert!(result.is_ok());

        // Test case: service name exists but actr_id doesn't match
        let actr_id1 = create_test_actr_id(1);
        let actr_id2 = create_test_actr_id(2);

        registry
            .register_service(
                actr_id1.clone(),
                test_type(),
                "test_service".to_string(),
                vec!["Test".to_string()],
                None,
            )
            .unwrap();

        // Attempt to unregister with wrong actr_id
        let result = registry.unregister_service(&actr_id2, "test_service");
        assert!(result.is_err()); // Only this case returns an error
    }

    #[test]
    fn test_service_status_update() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        registry
            .register_service(
                actr_id.clone(),
                test_type(),
                "test_service".to_string(),
                vec!["TestMessage".to_string()],
                None,
            )
            .unwrap();

        // Update service status to Busy
        let result =
            registry.update_service_status(&actr_id, "test_service", ServiceStatus::Busy, None);
        assert!(result.is_ok());

        // Verify status updated (Busy services should not appear in discovery results)
        let services = registry.discover_by_message_type(TEST_REALM, "TestMessage");
        assert_eq!(
            services.len(),
            0,
            "Services in Busy state should not be discovered"
        );

        // Update back to Available
        registry
            .update_service_status(&actr_id, "test_service", ServiceStatus::Available, None)
            .unwrap();
        let services = registry.discover_by_message_type(TEST_REALM, "TestMessage");
        assert_eq!(services.len(), 1);
    }

    #[test]
    fn test_load_metrics_update() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        registry
            .register_service(
                actr_id.clone(),
                test_type(),
                "test_service".to_string(),
                vec!["TestMessage".to_string()],
                None,
            )
            .unwrap();

        // Update load metrics
        let result = registry.update_load_metrics(&actr_id, 0, 0.8, 0.3);
        assert!(result.is_ok());

        // Verify metrics have been updated
        let services = registry.discover_by_service_name(TEST_REALM, "test_service");
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].service_availability_state, Some(0));
        assert_eq!(services[0].power_reserve, Some(0.8));
        assert_eq!(services[0].mailbox_backlog, Some(0.3));
    }

    #[test]
    fn test_discover_by_service_name() {
        let mut registry = ActrRegistry::new();
        let actr_id1 = create_test_actr_id(1);
        let actr_id2 = create_test_actr_id(2);

        // Register two instances with the same service name
        registry
            .register_service(
                actr_id1,
                test_type(),
                "api_service".to_string(),
                vec!["ApiMessage".to_string()],
                None,
            )
            .unwrap();

        registry
            .register_service(
                actr_id2,
                test_type(),
                "api_service".to_string(),
                vec!["ApiMessage".to_string()],
                None,
            )
            .unwrap();

        let services = registry.discover_by_service_name(TEST_REALM, "api_service");
        assert_eq!(services.len(), 2);

        let services = registry.discover_by_service_name(TEST_REALM, "nonexistent");
        assert_eq!(services.len(), 0);
    }

    #[test]
    fn test_unregister_actr() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        // Register multiple services
        registry
            .register_service(
                actr_id.clone(),
                test_type(),
                "service1".to_string(),
                vec!["Message1".to_string()],
                None,
            )
            .unwrap();

        registry
            .register_service(
                actr_id.clone(),
                test_type(),
                "service2".to_string(),
                vec!["Message2".to_string()],
                None,
            )
            .unwrap();

        // Verify service is registered
        assert_eq!(
            registry
                .discover_by_message_type(TEST_REALM, "Message1")
                .len(),
            1
        );
        assert_eq!(
            registry
                .discover_by_message_type(TEST_REALM, "Message2")
                .len(),
            1
        );

        // Unregister all services for the Actr
        registry.unregister_actr(&actr_id);

        // Verify all services have been removed
        assert_eq!(
            registry
                .discover_by_message_type(TEST_REALM, "Message1")
                .len(),
            0
        );
        assert_eq!(
            registry
                .discover_by_message_type(TEST_REALM, "Message2")
                .len(),
            0
        );
    }

    #[test]
    fn test_actrs_are_keyed_by_realm_and_serial() {
        let mut registry = ActrRegistry::new();
        let other_type = create_actr_type("test", "other");
        let same_serial_other_realm = create_actr_id(1, "other@example.com");
        let other_serial_same_realm = create_test_actr_id(2);
        for (actr_id, actr_type) in [
            (create_test_actr_id(1), test_type()),
            (same_serial_other_realm.clone(), other_type.clone()),
            (other_serial_same_realm.clone(), other_type.clone()),
        ] {
            registry
                .register_service(
                    actr_id,
                    actr_type,
                    "service".to_string(),
                    vec!["Message".to_string()],
                    None,
                )
                .unwrap();
        }
        assert_eq!(
            registry
                .discover_by_message_type(TEST_REALM, "Message")
                .len(),
            2
        );
        assert_eq!(
            registry
                .discover_by_message_type("other@example.com", "Message")
                .len(),
            1
        );
        assert_eq!(
            registry.get_actr_type(&create_test_actr_id(1)),
            Some(&test_type())
        );
        assert_eq!(
            registry.get_actr_type(&same_serial_other_realm),
            Some(&other_type)
        );

        registry.unregister_actr(&create_test_actr_id(1));
        assert_eq!(registry.get_actr_type(&create_test_actr_id(1)), None);
        assert_eq!(
            registry.get_actr_type(&same_serial_other_realm),
            Some(&other_type)
        );
        assert_eq!(
            registry.get_actr_type(&other_serial_same_realm),
            Some(&other_type)
        );
    }

    #[test]
    fn realms_with_the_same_type_and_serial_are_partitioned() {
        let mut registry = ActrRegistry::new();
        let other_realm = "other@example.com";
        let spec = actr_protocol::ServiceSpec {
            name: "echo.Echo".to_string(),
            ..Default::default()
        };
        let a = create_test_actr_id(7);
        let b = create_actr_id(7, other_realm);
        for actr_id in [a.clone(), b.clone()] {
            registry
                .register_service_full(
                    actr_id,
                    test_type(),
                    "svc".to_string(),
                    vec!["Message".to_string()],
                    None,
                    Some(spec.clone()),
                    None,
                    None,
                )
                .unwrap();
        }

        for (realm, actr_id) in [(TEST_REALM, &a), (other_realm, &b)] {
            let only = |services: Vec<&ServiceInfo>| {
                services
                    .iter()
                    .map(|s| s.actr_id.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                only(registry.discover_all(realm, None)),
                vec![actr_id.clone()]
            );
            assert_eq!(
                only(registry.discover_by_spec_name(realm, "echo.Echo")),
                vec![actr_id.clone()]
            );
            assert_eq!(
                only(registry.discover_by_message_type(realm, "Message")),
                vec![actr_id.clone()]
            );
            let by_type = registry.find_by_actr_type(realm, &test_type());
            assert_eq!(by_type.len(), 1);
            assert_eq!(&by_type[0].actr_id, actr_id);
        }
        assert!(registry.discover_all("third@example.com", None).is_empty());

        // A registration in one Realm clears only that Realm's restored
        // candidates.
        registry.mark_all_as_restored(TEST_REALM, "svc");
        registry.mark_all_as_restored(other_realm, "svc");
        registry
            .register_service(
                create_test_actr_id(8),
                test_type(),
                "svc".to_string(),
                vec![],
                None,
            )
            .unwrap();
        assert_eq!(
            registry.find_by_actr_type(TEST_REALM, &test_type()).len(),
            1
        );
        let other = registry.find_by_actr_type(other_realm, &test_type());
        assert_eq!(other.len(), 1);
        assert!(other[0].is_restored_from_storage);

        registry.unregister_actr(&b);
        assert!(
            registry
                .find_by_actr_type(other_realm, &test_type())
                .is_empty()
        );
        assert_eq!(
            registry.find_by_actr_type(TEST_REALM, &test_type()).len(),
            1
        );
    }

    #[test]
    fn test_service_with_capabilities() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        let mut tags = HashMap::new();
        tags.insert("region".to_string(), "us-west".to_string());

        let capabilities = ServiceCapabilities {
            max_concurrent_requests: Some(100),
            version_range: Some("1.0.0".to_string()),
            region: Some("us-west".to_string()),
            tags: Some(tags),
        };

        registry
            .register_service(
                actr_id,
                test_type(),
                "test_service".to_string(),
                vec!["TestMessage".to_string()],
                Some(capabilities),
            )
            .unwrap();

        let services = registry.discover_by_message_type(TEST_REALM, "TestMessage");
        assert_eq!(services.len(), 1);
        assert!(services[0].capabilities.is_some());
        assert_eq!(
            services[0].capabilities.as_ref().unwrap().region,
            Some("us-west".to_string())
        );
    }

    #[test]
    fn test_discover_by_requirements() {
        let mut registry = ActrRegistry::new();
        let actr_id1 = create_test_actr_id(1);
        let actr_id2 = create_test_actr_id(2);

        // Register services with region tags
        let mut tags_us = HashMap::new();
        tags_us.insert("env".to_string(), "prod".to_string());

        registry
            .register_service(
                actr_id1,
                test_type(),
                "service_us".to_string(),
                vec!["Message1".to_string()],
                Some(ServiceCapabilities {
                    max_concurrent_requests: None,
                    version_range: Some("2.0.0".to_string()),
                    region: Some("us-west".to_string()),
                    tags: Some(tags_us.clone()),
                }),
            )
            .unwrap();

        let mut tags_eu = HashMap::new();
        tags_eu.insert("env".to_string(), "dev".to_string());

        registry
            .register_service(
                actr_id2,
                test_type(),
                "service_eu".to_string(),
                vec!["Message1".to_string()],
                Some(ServiceCapabilities {
                    max_concurrent_requests: None,
                    version_range: Some("1.0.0".to_string()),
                    region: Some("eu-west".to_string()),
                    tags: Some(tags_eu),
                }),
            )
            .unwrap();

        // Query by region
        let requirements = ServiceRequirements {
            min_version: None,
            preferred_regions: Some(vec!["us-west".to_string()]),
            required_tags: None,
        };

        let services = registry.discover_by_requirements(TEST_REALM, &requirements);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].service_name, "service_us");

        // Query by tags
        let requirements = ServiceRequirements {
            min_version: None,
            preferred_regions: None,
            required_tags: Some(tags_us),
        };

        let services = registry.discover_by_requirements(TEST_REALM, &requirements);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].service_name, "service_us");
    }

    #[test]
    fn test_service_stats() {
        let mut registry = ActrRegistry::new();
        let actr_id1 = create_test_actr_id(1);
        let actr_id2 = create_test_actr_id(2);

        // Two different service names, both support Message1
        registry
            .register_service(
                actr_id1,
                test_type(),
                "service1".to_string(),
                vec!["Message1".to_string()],
                None,
            )
            .unwrap();

        registry
            .register_service(
                actr_id2,
                test_type(),
                "service2".to_string(),
                vec!["Message1".to_string()],
                None,
            )
            .unwrap();

        let stats = registry.get_service_stats(TEST_REALM);
        assert_eq!(stats.get("service1"), Some(&1)); // service1 has 1 instance
        assert_eq!(stats.get("service2"), Some(&1)); // service2 has 1 instance

        // get_message_type_stats() returns the number of service names per message type
        // Note: the current implementation may add duplicate service names to the index for each registered service instance
        let msg_stats = registry.get_message_type_stats(TEST_REALM);
        assert_eq!(msg_stats.get("Message1"), Some(&2)); // Message1 is supported by 2 service names
    }

    #[test]
    fn test_register_service_full_with_spec_and_acl() {
        let mut registry = ActrRegistry::new();
        let actr_id = create_test_actr_id(1);

        let service_spec = actr_protocol::ServiceSpec {
            name: "secure_service".to_string(),
            fingerprint: "sha256:test123".to_string(),
            description: Some("Test service".to_string()),
            protobufs: vec![],
            published_at: None,
            tags: vec![],
        };

        let acl = actr_protocol::Acl { rules: vec![] };

        let result = registry.register_service_full(
            actr_id.clone(),
            test_type(),
            "secure_service".to_string(),
            vec!["SecureMessage".to_string()],
            None,
            Some(service_spec.clone()),
            Some(acl),
            None,
        );

        assert!(result.is_ok());

        // Verify ServiceSpec can be retrieved
        let spec = registry.get_service_spec(&actr_id);
        assert!(spec.is_some());
        assert_eq!(spec.unwrap().fingerprint, "sha256:test123");

        // Verify ACL can be retrieved
        let acl = registry.get_acl(&actr_id);
        assert!(acl.is_some());
        assert_eq!(acl.unwrap().rules.len(), 0);
    }

    #[test]
    fn test_find_by_actr_type() {
        let mut registry = ActrRegistry::new();

        let actr_id1 = create_test_actr_id(1);
        let actr_id2 = create_test_actr_id(2);
        let actr_id3 = create_test_actr_id(3);

        registry
            .register_service(
                actr_id1,
                create_actr_type("acme", "worker"),
                "worker1".to_string(),
                vec!["Work".to_string()],
                None,
            )
            .unwrap();

        registry
            .register_service(
                actr_id2,
                create_actr_type("acme", "worker"),
                "worker2".to_string(),
                vec!["Work".to_string()],
                None,
            )
            .unwrap();

        registry
            .register_service(
                actr_id3,
                create_actr_type("other", "service"),
                "other_service".to_string(),
                vec!["Other".to_string()],
                None,
            )
            .unwrap();

        let target_type = ActrType {
            publisher: "acme".to_string(),
            name: "worker".to_string(),
            version: "1.0.0".to_string(),
        };

        let results = registry.find_by_actr_type(TEST_REALM, &target_type);
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|s| s.actr_type.publisher == "acme" && s.actr_type.name == "worker")
        );
    }

    #[test]
    fn test_discover_all_with_publisher_filter() {
        let mut registry = ActrRegistry::new();

        let actr_id1 = create_test_actr_id(1);
        let actr_id2 = create_test_actr_id(2);

        registry
            .register_service(
                actr_id1,
                create_actr_type("acme", "service1"),
                "s1".to_string(),
                vec!["M1".to_string()],
                None,
            )
            .unwrap();

        registry
            .register_service(
                actr_id2,
                create_actr_type("vendor", "service2"),
                "s2".to_string(),
                vec!["M2".to_string()],
                None,
            )
            .unwrap();

        // No filter
        let all = registry.discover_all(TEST_REALM, None);
        assert_eq!(all.len(), 2);

        // Filter by publisher
        let acme_only = registry.discover_all(TEST_REALM, Some("acme"));
        assert_eq!(acme_only.len(), 1);
        assert_eq!(acme_only[0].actr_type.publisher, "acme");
    }

    /// Actrs in different Realms never discover each other, even when a
    /// connection ACL rule names the source Realm; within a Realm the full
    /// Actr type decides.
    #[tokio::test]
    #[serial]
    async fn test_check_discovery_acl_cross_realm_and_full_type() -> anyhow::Result<()> {
        setup_test_db().await?;

        let source_realm = "source@example.com";
        let target_realm = "target@example.com";
        let other_realm = "other@acme.com";
        for name in [source_realm, target_realm, other_realm] {
            if RealmEntity::get(name).await?.is_none() {
                RealmEntity::create(name.to_string()).await?;
            }
        }

        let _ = ActrAcl::delete_by_target(target_realm, "acme/worker@1.0.0").await?;
        let rules = [
            ActrAcl::new_with_source_realm(
                target_realm.to_string(),
                Some(source_realm.to_string()),
                "acme/edge@1.0.0".to_string(),
                "acme/worker@1.0.0".to_string(),
                true,
            ),
            ActrAcl::new(
                target_realm.to_string(),
                "acme/edge@1.0.0".to_string(),
                "acme/worker@1.0.0".to_string(),
                true,
            ),
        ];
        ActrAcl::replace_for_target(target_realm, "acme/worker@1.0.0", &rules).await?;

        let edge = create_actr_type("acme", "edge");
        let worker = create_actr_type("acme", "worker");
        let to_target = create_actr_id(2, target_realm);

        let same_realm = create_actr_id(1, target_realm);
        let allowed =
            ActrRegistry::check_discovery_acl(&same_realm, &edge, &to_target, &worker).await?;
        assert!(allowed);

        for realm in [source_realm, other_realm] {
            let from_other_realm = create_actr_id(3, realm);
            let denied =
                ActrRegistry::check_discovery_acl(&from_other_realm, &edge, &to_target, &worker)
                    .await?;
            assert!(!denied, "cross-Realm discovery from {realm} must be denied");
        }

        let denied_wrong_publisher = ActrRegistry::check_discovery_acl(
            &same_realm,
            &create_actr_type("other", "edge"),
            &to_target,
            &worker,
        )
        .await?;
        assert!(!denied_wrong_publisher);

        Ok(())
    }

    /// Reproduce Ghost Candidates Bug:
    ///
    /// Real scenario: after loran restart, restore_from_storage() loads ActrId A (serial=xxx1)
    /// into memory. Then a new service process starts, Issuer assigns a new ActrId B (serial=xxx2),
    /// and calls register_service_full(). Without deduplication, both A (ghost) and B (real)
    /// coexist in memory under the same service_name.
    ///
    /// Expected (with bug): find_by_actr_type returns 2 candidates (A + B).
    /// Expected (after fix): find_by_actr_type returns 1 candidate (only B).
    #[test]
    fn test_ghost_candidates_double_register_same_actr_id() {
        let mut registry = ActrRegistry::new();

        let actr_type = ActrType {
            publisher: "acme".to_string(),
            name: "EchoService".to_string(),
            version: "0.0.1".to_string(),
        };

        // ActrId A: from SQLite restore (loaded by restore_from_storage during loran restart)
        let actr_id_a = create_test_actr_id(11111); // old serial

        // ActrId B: new service process registration, new serial assigned by Issuer
        let actr_id_b = create_test_actr_id(22222); // new serial, different from A

        // First registration: simulate loran restart loading ActrId A via restore_from_storage()
        // Immediately mark as storage-restored (matching the real restore_from_storage behavior)
        registry
            .register_service_full(
                actr_id_a.clone(),
                actr_type.clone(),
                "EchoService".to_string(),
                vec!["echo.EchoRequest".to_string()],
                None,
                None,
                None,
                None,
            )
            .unwrap();
        registry.mark_all_as_restored(TEST_REALM, "EchoService");

        let candidates = registry.find_by_actr_type(TEST_REALM, &actr_type);
        assert_eq!(
            candidates.len(),
            1,
            "After first registration (ActrId A) there should be only 1 candidate"
        );

        // Second registration: simulate a new service process starting, Issuer assigns new ActrId B, calls register_service_full
        // Memory already has A (ghost), B is pushed directly -> produces 2 entries
        registry
            .register_service_full(
                actr_id_b.clone(),
                actr_type.clone(),
                "EchoService".to_string(),
                vec!["echo.EchoRequest".to_string()],
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let candidates_after = registry.find_by_actr_type(TEST_REALM, &actr_type);

        // With bug: memory [ActrId A (ghost), ActrId B (real)] -> returns 2 candidates -> FAIL
        // After fix: registering B clears old entry -> only B retained -> returns 1 candidate -> PASS
        assert_eq!(
            candidates_after.len(),
            1,
            "[BUG DETECTED] After registering ActrId B (serial=22222), memory contains both ActrId A (serial=11111, ghost) and B, \
             find_by_actr_type returned {} candidates, expected 1.\
             \nCause: register_service_full() did not clear old entries under the same service_name (different actr_id).",
            candidates_after.len()
        );
    }

    #[test]
    fn test_find_by_actr_type_requires_exact_version() {
        let mut registry = ActrRegistry::new();

        let actr_id = create_test_actr_id(1);

        registry
            .register_service(
                actr_id,
                create_actr_type("acme", "worker"),
                "worker1".to_string(),
                vec!["Work".to_string()],
                None,
            )
            .unwrap();

        let target_type = ActrType {
            publisher: "acme".to_string(),
            name: "worker".to_string(),
            version: "2.0.0".to_string(),
        };

        let results = registry.find_by_actr_type(TEST_REALM, &target_type);
        assert!(results.is_empty(), "version mismatch must not match");
    }

    #[tokio::test]
    async fn test_restore_service_from_storage_preserves_actr_version() {
        let actr_id = create_test_actr_id(914_562_612_010_752);
        let actr_type = ActrType {
            publisher: "acme".to_string(),
            name: "BotService".to_string(),
            version: "4.0.0".to_string(),
        };
        let service = ServiceInfo {
            actr_id: actr_id.clone(),
            actr_type: actr_type.clone(),
            service_name: "acme:BotService".to_string(),
            message_types: vec!["acme.Ask".to_string()],
            capabilities: None,
            status: ServiceStatus::Available,
            last_heartbeat_time_secs: current_timestamp(),
            service_spec: None,
            acl: None,
            service_availability_state: None,
            power_reserve: None,
            mailbox_backlog: None,
            worst_dependency_health_state: None,
            geo_location: None,
            is_exact_match: false,
            sticky_client_ids: vec![],
            ws_address: None,
            is_restored_from_storage: false,
        };

        let storage = Arc::new(
            ActrRegistryStorage::new(":memory:", Some(3600))
                .await
                .unwrap(),
        );
        storage.save_service(&service).await.unwrap();

        let mut registry = ActrRegistry::new();
        registry.set_storage(storage);

        assert!(
            registry
                .restore_service_from_storage(&actr_id)
                .await
                .unwrap()
        );
        registry
            .update_load_metrics(&actr_id, 0, 0.75, 0.1)
            .unwrap();

        registry.unregister_actr_memory_only(&actr_id);
        assert!(
            registry
                .find_by_actr_type(TEST_REALM, &actr_type)
                .is_empty()
        );

        assert!(
            registry
                .restore_service_from_storage(&actr_id)
                .await
                .unwrap()
        );
        registry
            .update_load_metrics(&actr_id, 0, 0.75, 0.1)
            .unwrap();

        let candidates = registry.find_by_actr_type(TEST_REALM, &actr_type);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].actr_id, actr_id);
        assert_eq!(candidates[0].power_reserve, Some(0.75));

        assert!(
            !registry
                .restore_service_from_storage(&actr_id)
                .await
                .unwrap(),
            "a repeated restore with no index changes must report false"
        );
        let candidates_after_retry = registry.find_by_actr_type(TEST_REALM, &actr_type);
        assert_eq!(candidates_after_retry.len(), 1);
        assert_eq!(candidates_after_retry[0].power_reserve, Some(0.75));

        let services_by_message = registry.discover_by_message_type(TEST_REALM, "acme.Ask");
        assert_eq!(services_by_message.len(), 1);
        assert_eq!(
            registry.get_message_type_stats(TEST_REALM).get("acme.Ask"),
            Some(&1)
        );

        registry
            .register_service_full(
                actr_id.clone(),
                actr_type.clone(),
                service.service_name.clone(),
                service.message_types.clone(),
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let candidates_after_registration = registry.find_by_actr_type(TEST_REALM, &actr_type);
        assert_eq!(candidates_after_registration.len(), 1);
        assert_eq!(candidates_after_registration[0].actr_id, actr_id);
        assert!(!candidates_after_registration[0].is_restored_from_storage);

        let services_by_message = registry.discover_by_message_type(TEST_REALM, "acme.Ask");
        assert_eq!(services_by_message.len(), 1);
        assert_eq!(
            registry.get_message_type_stats(TEST_REALM).get("acme.Ask"),
            Some(&1)
        );
        assert_eq!(
            registry.realms[TEST_REALM].actr_index.get(&actr_id),
            Some(&vec![service.service_name])
        );
    }
}
