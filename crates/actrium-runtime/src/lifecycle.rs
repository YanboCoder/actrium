//! Durable Service lifecycle, identity-preserving operations, and creation saga.
//!
//! The persisted inventory deliberately keeps lifecycle, desired state,
//! reachability, health, attachment, and placement as independent fields. No
//! private key or provider credential is written to these files.

use std::{
    collections::HashMap,
    fs::{self, File},
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use actrium_core::session::{AttachRequest, ProgramRelease, VerifiedChannel};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::{AttachOutcome, InMemorySessionService, SessionError, SessionStatus};

const SCHEMA_VERSION: u32 = 1;
const INSTANCE_FILE: &str = "instance.json";
const TOMBSTONE_FILE: &str = "tombstone.json";
const START_LOCK_FILE: &str = "start.lock";
const LIFECYCLE_LOCK_FILE: &str = "lifecycle.lock";
const OPERATION_LOCK_STRIPES: usize = 64;
const PRIVATE_DIRECTORIES: [&str; 5] = [
    "actr-store",
    "workload-state",
    "snapshots",
    "logs",
    "identity",
];

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error("Service not found: {0}")]
    NotFound(String),
    #[error("Service was permanently deleted: {0}")]
    Deleted(String),
    #[error("invalid lifecycle transition from {from:?} to {to:?}")]
    InvalidTransition {
        from: LifecycleState,
        to: LifecycleState,
    },
    #[error("idempotency key was already used for a different creation request")]
    IdempotencyConflict,
    #[error("another lifecycle manager is already starting Service {0}")]
    ConcurrentStart(String),
    #[error("another lifecycle manager is already creating idempotency key {0}")]
    ConcurrentCreation(String),
    #[error("another lifecycle operation or recovery is active")]
    ConcurrentLifecycleOperation,
    #[error("cannot recover while another lifecycle operation or recovery is active")]
    ConcurrentRecovery,
    #[error("Service {actr_id} cannot Attach while lifecycle is {state:?}")]
    NotAttachable {
        actr_id: String,
        state: LifecycleState,
    },
    #[error("invalid lifecycle request: {0}")]
    InvalidRequest(String),
    #[error("injected lifecycle failure: {0}")]
    Injected(String),
    #[error("session integration failed: {0}")]
    Session(#[from] SessionError),
    #[error("lifecycle storage I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("lifecycle storage JSON failed: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    Creating,
    Stopped,
    Starting,
    Running,
    Suspended,
    Stopping,
    Migrating,
    Archived,
    Trashed,
    Deleting,
    Deleted,
}

impl LifecycleState {
    pub fn can_transition_to(self, next: Self) -> bool {
        use LifecycleState::*;
        matches!(
            (self, next),
            (Creating, Stopped)
                | (Stopped, Starting)
                | (Starting, Running)
                | (Starting, Stopped)
                | (Running, Suspended)
                | (Suspended, Running)
                | (Running, Stopping)
                | (Suspended, Stopping)
                | (Stopping, Stopped)
                | (Stopped, Migrating)
                | (Running, Migrating)
                | (Migrating, Stopped)
                | (Stopped, Archived)
                | (Archived, Stopped)
                | (Stopped, Trashed)
                | (Archived, Trashed)
                | (Trashed, Stopped)
                | (Trashed, Deleting)
                | (Deleting, Deleted)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Running,
    Stopped,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reachability {
    Online,
    Offline,
    Unreachable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    Degraded,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentState {
    Idle,
    Leased,
    Occupied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Local,
    Remote,
}

impl Placement {
    fn location(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialState {
    Active,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceBinding {
    pub workspace_id: String,
    pub display_name: String,
    pub provider: String,
    /// Opaque host-owned locator, not a Guest-visible path.
    pub locator: String,
    pub access_mode: String,
    /// Reference to an OS-protected credential, never the credential itself.
    pub credential_ref: Option<String>,
    pub lease_policy: String,
    pub created_at_epoch_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateInstanceRequest {
    pub idempotency_key: String,
    pub package_sources: Vec<String>,
    pub program_release: ProgramRelease,
    pub service_package_digest: String,
    pub front_package_digest: Option<String>,
    pub privacy_contract_digest: Option<String>,
    pub realm_name: String,
    pub workspace: Option<WorkspaceBinding>,
    pub metadata: Option<Value>,
    pub requested_permissions: Vec<String>,
}

impl CreateInstanceRequest {
    pub fn new(
        idempotency_key: impl Into<String>,
        program_release: ProgramRelease,
        service_package_digest: impl Into<String>,
        realm_name: impl Into<String>,
    ) -> Self {
        Self {
            idempotency_key: idempotency_key.into(),
            package_sources: Vec::new(),
            program_release,
            service_package_digest: service_package_digest.into(),
            front_package_digest: None,
            privacy_contract_digest: None,
            realm_name: realm_name.into(),
            workspace: None,
            metadata: None,
            requested_permissions: Vec::new(),
        }
    }
}

/// Durable creation checkpoints. The host observer can attach real package,
/// approval, runtime, and Front handoff side effects to these checkpoints.
/// StorageCommitted is the point at which the instance joins local Inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreationStage {
    Prepared,
    PackageVerified,
    UserApproved,
    IdentityAllocated,
    StorageCommitted,
    ServiceStarted,
    FrontAttached,
    Completed,
}

impl CreationStage {
    fn next(self) -> Option<Self> {
        use CreationStage::*;
        Some(match self {
            Prepared => PackageVerified,
            PackageVerified => UserApproved,
            UserApproved => IdentityAllocated,
            IdentityAllocated => StorageCommitted,
            StorageCommitted => ServiceStarted,
            ServiceStarted => FrontAttached,
            FrontAttached => Completed,
            Completed => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreationIntent {
    pub schema_version: u32,
    pub idempotency_key: String,
    pub package_sources: Vec<String>,
    pub program_release: ProgramRelease,
    pub service_package_digest: String,
    pub front_package_digest: Option<String>,
    pub privacy_contract_digest: Option<String>,
    pub realm_name: String,
    pub workspace_selection: Option<WorkspaceBinding>,
    pub workspace_metadata: Option<Value>,
    pub requested_permissions: Vec<String>,
    pub stage: CreationStage,
    pub result_actr_id: Option<String>,
    pub runtime_instance_id: Option<String>,
    pub created_at_epoch_secs: u64,
    pub updated_at_epoch_secs: u64,
}

impl CreationIntent {
    fn new(request: &CreateInstanceRequest, now: u64) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            idempotency_key: request.idempotency_key.clone(),
            package_sources: request.package_sources.clone(),
            program_release: request.program_release.clone(),
            service_package_digest: request.service_package_digest.clone(),
            front_package_digest: request.front_package_digest.clone(),
            privacy_contract_digest: request.privacy_contract_digest.clone(),
            realm_name: request.realm_name.clone(),
            workspace_selection: request.workspace.clone(),
            workspace_metadata: request.metadata.clone(),
            requested_permissions: request.requested_permissions.clone(),
            stage: CreationStage::Prepared,
            result_actr_id: None,
            runtime_instance_id: None,
            created_at_epoch_secs: now,
            updated_at_epoch_secs: now,
        }
    }

    fn matches(&self, request: &CreateInstanceRequest) -> bool {
        self.idempotency_key == request.idempotency_key
            && self.package_sources == request.package_sources
            && program_eq(&self.program_release, &request.program_release)
            && self.service_package_digest == request.service_package_digest
            && self.front_package_digest == request.front_package_digest
            && self.privacy_contract_digest == request.privacy_contract_digest
            && self.realm_name == request.realm_name
            && self.workspace_selection == request.workspace
            && self.workspace_metadata == request.metadata
            && self.requested_permissions == request.requested_permissions
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceInstance {
    pub schema_version: u32,
    pub actr_id: String,
    pub actr_id_hash: String,
    pub program_release: ProgramRelease,
    pub service_package_digest: String,
    pub realm_name: String,
    pub runtime_instance_id: String,
    /// Instance-relative path; absolute host paths are not persisted.
    pub store_path: String,
    pub workspace: Option<WorkspaceBinding>,
    pub metadata: Option<Value>,
    pub permission_grants: Vec<String>,
    pub credential_state: CredentialState,
    pub lifecycle_state: LifecycleState,
    pub desired_state: DesiredState,
    pub reachability: Reachability,
    pub health: Health,
    pub attachment: AttachmentState,
    pub placement: Placement,
    pub runtime_location: String,
    pub created_at_epoch_secs: u64,
    pub last_opened_at_epoch_secs: Option<u64>,
    pub updated_at_epoch_secs: u64,
}

impl ServiceInstance {
    fn creating(intent: &CreationIntent) -> Result<Self, LifecycleError> {
        let actr_id = required_actr_id(intent)?.to_owned();
        let runtime_instance_id = required_runtime_id(intent)?.to_owned();
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            actr_id_hash: actr_id_hash(&actr_id),
            actr_id,
            program_release: intent.program_release.clone(),
            service_package_digest: intent.service_package_digest.clone(),
            realm_name: intent.realm_name.clone(),
            runtime_instance_id,
            store_path: "actr-store".into(),
            workspace: None,
            metadata: None,
            permission_grants: Vec::new(),
            credential_state: CredentialState::Active,
            lifecycle_state: LifecycleState::Creating,
            desired_state: DesiredState::Stopped,
            reachability: Reachability::Offline,
            health: Health::Unknown,
            attachment: AttachmentState::Idle,
            placement: Placement::Local,
            runtime_location: "local".into(),
            created_at_epoch_secs: intent.created_at_epoch_secs,
            last_opened_at_epoch_secs: None,
            updated_at_epoch_secs: now_epoch_secs(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TombstoneReason {
    CreationIncomplete,
    Purged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceTombstone {
    pub schema_version: u32,
    pub actr_id: String,
    pub actr_id_hash: String,
    pub realm_name: String,
    pub runtime_instance_id: String,
    pub lifecycle_state: LifecycleState,
    pub credential_state: CredentialState,
    pub reason: TombstoneReason,
    pub recoverable: bool,
    pub created_at_epoch_secs: u64,
    pub updated_at_epoch_secs: u64,
}

#[derive(Debug, Clone)]
pub struct UpgradeOutcome {
    pub previous: ServiceInstance,
    pub upgraded: ServiceInstance,
}

struct FileLockGuard {
    path: PathBuf,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct ActiveGuard {
    _lifecycle: File,
    _ownership: File,
}

struct Inner {
    root: PathBuf,
    sessions: Option<InMemorySessionService>,
    locks: [Arc<AsyncMutex<()>>; OPERATION_LOCK_STRIPES],
    // One shared root lock and one exclusive per-Actr ownership lock per live
    // instance, retained across API calls. Both close automatically on crash.
    active_guards: Mutex<HashMap<String, ActiveGuard>>,
}

/// Local durable lifecycle manager. Clones share operation locks and the
/// optional session integration.
#[derive(Clone)]
pub struct LifecycleService {
    inner: Arc<Inner>,
}

impl LifecycleService {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, LifecycleError> {
        Self::open_inner(root.into(), None)
    }

    pub fn with_session_service(
        root: impl Into<PathBuf>,
        sessions: InMemorySessionService,
    ) -> Result<Self, LifecycleError> {
        Self::open_inner(root.into(), Some(sessions))
    }

    fn open_inner(
        root: PathBuf,
        sessions: Option<InMemorySessionService>,
    ) -> Result<Self, LifecycleError> {
        fs::create_dir_all(root.join("services"))?;
        fs::create_dir_all(root.join("creation-intents"))?;
        fs::create_dir_all(root.join("active-locks"))?;
        Ok(Self {
            inner: Arc::new(Inner {
                root,
                sessions,
                locks: std::array::from_fn(|_| Arc::new(AsyncMutex::new(()))),
                active_guards: Mutex::new(HashMap::new()),
            }),
        })
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    pub fn session_service(&self) -> Option<&InMemorySessionService> {
        self.inner.sessions.as_ref()
    }

    pub fn instance_dir(&self, actr_id: &str) -> PathBuf {
        self.inner.root.join("services").join(actr_id_hash(actr_id))
    }

    pub fn store_dir(&self, actr_id: &str) -> PathBuf {
        self.instance_dir(actr_id).join("actr-store")
    }

    fn intent_path(&self, idempotency_key: &str) -> PathBuf {
        self.inner
            .root
            .join("creation-intents")
            .join(format!("{}.json", actr_id_hash(idempotency_key)))
    }

    fn instance_path(&self, actr_id: &str) -> PathBuf {
        self.instance_dir(actr_id).join(INSTANCE_FILE)
    }

    fn tombstone_path(&self, actr_id: &str) -> PathBuf {
        self.instance_dir(actr_id).join(TOMBSTONE_FILE)
    }

    fn operation_lock(&self, key: String) -> Arc<AsyncMutex<()>> {
        // Fixed striping keeps the registry bounded without changing the lock
        // identity while holders or waiters for the same key are active.
        let digest = Sha256::digest(key.as_bytes());
        let index = usize::from(digest[0]) % OPERATION_LOCK_STRIPES;
        Arc::clone(&self.inner.locks[index])
    }

    fn lifecycle_lock_file(&self) -> Result<File, LifecycleError> {
        Ok(File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.inner.root.join(LIFECYCLE_LOCK_FILE))?)
    }

    fn lock_operation(&self) -> Result<File, LifecycleError> {
        let file = self.lifecycle_lock_file()?;
        // Never block an async executor behind recovery, which may itself be
        // awaiting session invalidation. Callers can retry this busy result.
        match file.try_lock_shared() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(LifecycleError::ConcurrentLifecycleOperation)
            }
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn lock_recovery(&self) -> Result<File, LifecycleError> {
        let file = self.lifecycle_lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(LifecycleError::ConcurrentRecovery),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn lock_active_instance(&self, actr_id: &str) -> Result<Option<File>, LifecycleError> {
        // Unknown actrs must not leave a permanent lock file behind. This is
        // only an allocation check; callers still read the authoritative record
        // after acquiring the lock when an instance exists.
        if !self.instance_path(actr_id).exists() {
            self.ensure_not_purged(actr_id)?;
            return Err(LifecycleError::NotFound(actr_id.into()));
        }
        let guards = self
            .inner
            .active_guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guards.contains_key(actr_id) {
            return Ok(None);
        }
        drop(guards);

        let path = self
            .inner
            .root
            .join("active-locks")
            .join(format!("{}.lock", actr_id_hash(actr_id)));
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(LifecycleError::ConcurrentLifecycleOperation)
            }
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn retain_active_guard(&self, actr_id: &str, lifecycle: File, ownership: Option<File>) {
        let mut guards = self
            .inner
            .active_guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ownership = ownership
            .or_else(|| guards.remove(actr_id).map(|guard| guard._ownership))
            .expect("an active transition must own or acquire the Actr lock");
        guards.insert(
            actr_id.into(),
            ActiveGuard {
                _lifecycle: lifecycle,
                _ownership: ownership,
            },
        );
    }

    fn release_active_guard(&self, actr_id: &str) {
        self.inner
            .active_guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(actr_id);
    }

    pub fn creation_intent(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<CreationIntent>, LifecycleError> {
        read_optional_json(&self.intent_path(idempotency_key))
    }

    pub fn instance(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        self.ensure_not_purged(actr_id)?;
        if let Some(instance) = read_optional_json(&self.instance_path(actr_id))? {
            return self.validate_instance(actr_id, instance);
        }
        Err(LifecycleError::NotFound(actr_id.into()))
    }

    fn ensure_not_purged(&self, actr_id: &str) -> Result<(), LifecycleError> {
        if read_optional_json::<InstanceTombstone>(&self.tombstone_path(actr_id))?
            .is_some_and(|tombstone| tombstone.reason == TombstoneReason::Purged)
        {
            return Err(LifecycleError::Deleted(actr_id.into()));
        }
        Ok(())
    }

    pub fn tombstone(&self, actr_id: &str) -> Result<Option<InstanceTombstone>, LifecycleError> {
        read_optional_json(&self.tombstone_path(actr_id))
    }

    fn validate_instance(
        &self,
        actr_id: &str,
        instance: ServiceInstance,
    ) -> Result<ServiceInstance, LifecycleError> {
        if instance.schema_version != SCHEMA_VERSION
            || instance.actr_id != actr_id
            || instance.actr_id_hash != actr_id_hash(actr_id)
        {
            return Err(LifecycleError::InvalidRequest(
                "instance identity, schema, or hash does not match its directory".into(),
            ));
        }
        Ok(instance)
    }

    pub async fn create(
        &self,
        request: CreateInstanceRequest,
    ) -> Result<ServiceInstance, LifecycleError> {
        self.create_with_observer(request, |_| Ok(())).await
    }

    /// Runs or resumes a durable creation saga. The observer runs after the
    /// named stage has been atomically persisted. Returning an error simulates
    /// a host crash without erasing the intent or an allocated ActrId.
    pub async fn create_with_observer<F>(
        &self,
        request: CreateInstanceRequest,
        mut observer: F,
    ) -> Result<ServiceInstance, LifecycleError>
    where
        F: FnMut(CreationStage) -> Result<(), LifecycleError>,
    {
        validate_create_request(&request)?;
        let operation_lock = self.operation_lock(format!("create:{}", request.idempotency_key));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _creation_lock = self.acquire_creation_lock(&request.idempotency_key)?;
        let path = self.intent_path(&request.idempotency_key);
        let mut intent = if let Some(existing) = read_optional_json::<CreationIntent>(&path)? {
            if !existing.matches(&request) {
                return Err(LifecycleError::IdempotencyConflict);
            }
            existing
        } else {
            let intent = CreationIntent::new(&request, now_epoch_secs());
            atomic_write_json(&path, &intent)?;
            observer(CreationStage::Prepared)?;
            intent
        };

        while let Some(next) = intent.stage.next() {
            if let Some(actr_id) = intent.result_actr_id.as_deref() {
                self.ensure_not_purged(actr_id)?;
            }
            match next {
                CreationStage::Prepared => unreachable!("Prepared has no predecessor"),
                CreationStage::PackageVerified | CreationStage::UserApproved => {
                    self.commit_stage(&path, &mut intent, next)?;
                }
                CreationStage::IdentityAllocated => {
                    self.allocate_identity(&mut intent)?;
                    self.commit_stage(&path, &mut intent, next)?;
                    self.persist_allocated_identity(&intent)?;
                }
                CreationStage::StorageCommitted => {
                    self.commit_storage(&intent)?;
                    self.commit_stage(&path, &mut intent, next)?;
                }
                CreationStage::ServiceStarted | CreationStage::FrontAttached => {
                    self.commit_stage(&path, &mut intent, next)?;
                }
                CreationStage::Completed => {
                    self.commit_stage(&path, &mut intent, next)?;
                    self.clear_creation_tombstone(required_actr_id(&intent)?)?;
                }
            }
            observer(next)?;
        }

        let actr_id = required_actr_id(&intent)?;
        self.clear_creation_tombstone(actr_id)?;
        self.instance(actr_id)
    }

    fn clear_creation_tombstone(&self, actr_id: &str) -> Result<(), LifecycleError> {
        let path = self.tombstone_path(actr_id);
        if read_optional_json::<InstanceTombstone>(&path)?
            .is_some_and(|tombstone| tombstone.reason == TombstoneReason::CreationIncomplete)
        {
            remove_if_exists(&path)?;
        }
        Ok(())
    }

    fn commit_stage(
        &self,
        path: &Path,
        intent: &mut CreationIntent,
        stage: CreationStage,
    ) -> Result<(), LifecycleError> {
        intent.stage = stage;
        intent.updated_at_epoch_secs = now_epoch_secs();
        atomic_write_json(path, intent)
    }

    fn allocate_identity(&self, intent: &mut CreationIntent) -> Result<(), LifecycleError> {
        if intent.result_actr_id.is_some() || intent.runtime_instance_id.is_some() {
            if intent.result_actr_id.is_none() || intent.runtime_instance_id.is_none() {
                return Err(LifecycleError::InvalidRequest(
                    "creation intent has a partial identity allocation".into(),
                ));
            }
            return Ok(());
        }
        let serial = Uuid::new_v4().simple().to_string()[..12].to_owned();
        let actr_id = format!("{serial}.{}", intent.realm_name);
        let dir = self.instance_dir(&actr_id);
        if dir.join(INSTANCE_FILE).exists() || dir.join(TOMBSTONE_FILE).exists() {
            return Err(LifecycleError::InvalidRequest(
                "allocated ActrId collides with an existing identity or tombstone".into(),
            ));
        }
        intent.result_actr_id = Some(actr_id);
        intent.runtime_instance_id = Some(fresh_runtime_instance_id());
        Ok(())
    }

    fn persist_allocated_identity(&self, intent: &CreationIntent) -> Result<(), LifecycleError> {
        let actr_id = required_actr_id(intent)?;
        self.ensure_not_purged(actr_id)?;
        let dir = self.instance_dir(actr_id);
        fs::create_dir_all(&dir)?;
        let tombstone = InstanceTombstone {
            schema_version: SCHEMA_VERSION,
            actr_id: actr_id.into(),
            actr_id_hash: actr_id_hash(actr_id),
            realm_name: intent.realm_name.clone(),
            runtime_instance_id: required_runtime_id(intent)?.into(),
            lifecycle_state: LifecycleState::Creating,
            credential_state: CredentialState::Active,
            reason: TombstoneReason::CreationIncomplete,
            recoverable: true,
            created_at_epoch_secs: intent.created_at_epoch_secs,
            updated_at_epoch_secs: now_epoch_secs(),
        };
        if !dir.join(INSTANCE_FILE).exists() {
            atomic_write_json(&dir.join(TOMBSTONE_FILE), &tombstone)?;
            atomic_write_json(
                &dir.join(INSTANCE_FILE),
                &ServiceInstance::creating(intent)?,
            )?;
        }
        Ok(())
    }

    fn commit_storage(&self, intent: &CreationIntent) -> Result<(), LifecycleError> {
        let actr_id = required_actr_id(intent)?;
        self.ensure_not_purged(actr_id)?;
        let dir = self.instance_dir(actr_id);
        fs::create_dir_all(&dir)?;
        for private_dir in PRIVATE_DIRECTORIES {
            fs::create_dir_all(dir.join(private_dir))?;
        }
        let mut instance = ServiceInstance::creating(intent)?;
        instance.lifecycle_state = LifecycleState::Stopped;
        instance.workspace = intent.workspace_selection.clone();
        instance.metadata = intent.workspace_metadata.clone();
        instance.permission_grants = intent.requested_permissions.clone();
        atomic_write_json(&dir.join(INSTANCE_FILE), &instance)?;
        Ok(())
    }

    fn acquire_creation_lock(
        &self,
        idempotency_key: &str,
    ) -> Result<FileLockGuard, LifecycleError> {
        let dir = self.inner.root.join("creation-intents");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.lock", actr_id_hash(idempotency_key)));
        let mut file = match File::options().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(LifecycleError::ConcurrentCreation(idempotency_key.into()));
            }
            Err(error) => return Err(error.into()),
        };
        let guard = FileLockGuard { path };
        writeln!(file, "pid={}", std::process::id())?;
        file.sync_all()?;
        Ok(guard)
    }

    fn acquire_start_lock(&self, actr_id: &str) -> Result<FileLockGuard, LifecycleError> {
        let dir = self.instance_dir(actr_id);
        fs::create_dir_all(&dir)?;
        let path = dir.join(START_LOCK_FILE);
        let mut file = match File::options().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(LifecycleError::ConcurrentStart(actr_id.into()));
            }
            Err(error) => return Err(error.into()),
        };
        let guard = FileLockGuard { path };
        writeln!(file, "{actr_id}\npid={}", std::process::id())?;
        file.sync_all()?;
        Ok(guard)
    }

    pub async fn start(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        self.start_with(actr_id, || Ok(())).await
    }

    pub async fn start_with<F>(
        &self,
        actr_id: &str,
        start: F,
    ) -> Result<ServiceInstance, LifecycleError>
    where
        F: FnOnce() -> Result<(), LifecycleError>,
    {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let lifecycle_guard = self.lock_operation()?;
        let _start_lock = self.acquire_start_lock(actr_id)?;
        let active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        ensure_transition(&instance, LifecycleState::Starting)?;
        instance.desired_state = DesiredState::Running;
        instance.reachability = Reachability::Unknown;
        instance.health = Health::Unknown;
        self.persist_transition(&mut instance, LifecycleState::Starting)?;

        if let Err(error) = start() {
            instance.reachability = Reachability::Offline;
            instance.health = Health::Failed;
            instance.attachment = AttachmentState::Idle;
            self.persist_transition(&mut instance, LifecycleState::Stopped)?;
            return Err(error);
        }

        instance.reachability = Reachability::Online;
        instance.health = Health::Healthy;
        instance.attachment = AttachmentState::Idle;
        instance.last_opened_at_epoch_secs = Some(now_epoch_secs());
        self.persist_transition(&mut instance, LifecycleState::Running)?;
        self.retain_active_guard(actr_id, lifecycle_guard, active_guard);
        Ok(instance)
    }

    pub async fn stop(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        self.stop_with(actr_id, self.invalidate_and_rotate()).await
    }

    async fn stop_with<F>(
        &self,
        actr_id: &str,
        invalidate: F,
    ) -> Result<ServiceInstance, LifecycleError>
    where
        F: Future<Output = Result<String, LifecycleError>> + Send,
    {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        // Stopping is a committed, resumable checkpoint. The owner retains its
        // active guard across an interrupted invalidation, so only that owner
        // can finish the transition and release the lease for recovery.
        if instance.lifecycle_state == LifecycleState::Stopped {
            self.release_active_guard(actr_id);
            return Ok(instance);
        }
        if instance.lifecycle_state != LifecycleState::Stopping {
            ensure_transition(&instance, LifecycleState::Stopping)?;
            self.mark_offline(&mut instance, DesiredState::Stopped);
            self.persist_transition(&mut instance, LifecycleState::Stopping)?;
        }
        let runtime_instance_id = invalidate.await?;
        instance.runtime_instance_id = runtime_instance_id;
        self.persist_transition(&mut instance, LifecycleState::Stopped)?;
        self.release_active_guard(actr_id);
        Ok(instance)
    }

    /// Stop an instance and persist the intent to restart it. This is only a
    /// durable state transition: no workload is started here. After the Host
    /// has actually started the runtime, it must call [`Self::mark_running`]
    /// with the returned runtime instance identity. A failed or abandoned Host
    /// start must instead call [`Self::mark_start_failed`] with that identity.
    pub async fn restart(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let lifecycle_guard = self.lock_operation()?;
        let _start_lock = self.acquire_start_lock(actr_id)?;
        let active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        if !matches!(
            instance.lifecycle_state,
            LifecycleState::Running
                | LifecycleState::Suspended
                | LifecycleState::Stopped
                | LifecycleState::Stopping
        ) {
            return Err(invalid_transition(&instance, LifecycleState::Starting));
        }
        if instance.lifecycle_state != LifecycleState::Stopped {
            if instance.lifecycle_state != LifecycleState::Stopping {
                self.mark_offline(&mut instance, DesiredState::Stopped);
                self.persist_transition(&mut instance, LifecycleState::Stopping)?;
            }
            let runtime_instance_id = self.invalidate_and_rotate().await?;
            instance.runtime_instance_id = runtime_instance_id;
            self.persist_transition(&mut instance, LifecycleState::Stopped)?;
        } else {
            instance.runtime_instance_id = self.invalidate_and_rotate().await?;
            self.persist(&mut instance)?;
        }

        instance.desired_state = DesiredState::Running;
        instance.reachability = Reachability::Unknown;
        instance.health = Health::Unknown;
        instance.attachment = AttachmentState::Idle;
        self.persist_transition(&mut instance, LifecycleState::Starting)?;
        self.retain_active_guard(actr_id, lifecycle_guard, active_guard);
        Ok(instance)
    }

    /// Commit a Host-confirmed runtime start. The generation check prevents a
    /// stale start completion from marking a later restart as Online.
    pub async fn mark_running(
        &self,
        actr_id: &str,
        runtime_instance_id: &str,
    ) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let lifecycle_guard = self.lock_operation()?;
        let active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        // Only a pending start can commit Running. In particular, do not let a
        // stale completion revive a suspended instance through the ordinary
        // Suspended -> Running transition.
        if instance.lifecycle_state != LifecycleState::Starting {
            return Err(invalid_transition(&instance, LifecycleState::Running));
        }
        if instance.runtime_instance_id != runtime_instance_id {
            return Err(LifecycleError::InvalidRequest(
                "the running runtime instance does not match the pending start".into(),
            ));
        }
        instance.reachability = Reachability::Online;
        instance.health = Health::Healthy;
        instance.attachment = AttachmentState::Idle;
        instance.last_opened_at_epoch_secs = Some(now_epoch_secs());
        self.persist_transition(&mut instance, LifecycleState::Running)?;
        self.retain_active_guard(actr_id, lifecycle_guard, active_guard);
        Ok(instance)
    }

    /// Commit a Host-confirmed start failure or cancellation. The state and
    /// generation checks prevent a late failure from stopping a newer start,
    /// while the active-owner lock prevents another manager from releasing it.
    pub async fn mark_start_failed(
        &self,
        actr_id: &str,
        runtime_instance_id: &str,
    ) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        if instance.lifecycle_state != LifecycleState::Starting {
            return Err(invalid_transition(&instance, LifecycleState::Stopped));
        }
        if instance.runtime_instance_id != runtime_instance_id {
            return Err(LifecycleError::InvalidRequest(
                "the failed runtime instance does not match the pending start".into(),
            ));
        }
        self.mark_offline(&mut instance, DesiredState::Stopped);
        instance.health = Health::Failed;
        self.persist_transition(&mut instance, LifecycleState::Stopped)?;
        self.release_active_guard(actr_id);
        Ok(instance)
    }

    pub async fn suspend(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let lifecycle_guard = self.lock_operation()?;
        let active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        ensure_transition(&instance, LifecycleState::Suspended)?;
        instance.desired_state = DesiredState::Running;
        instance.reachability = Reachability::Offline;
        instance.health = Health::Unknown;
        self.persist_transition(&mut instance, LifecycleState::Suspended)?;
        self.retain_active_guard(actr_id, lifecycle_guard, active_guard);
        Ok(instance)
    }

    pub async fn resume(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let lifecycle_guard = self.lock_operation()?;
        let active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        ensure_transition(&instance, LifecycleState::Running)?;
        instance.desired_state = DesiredState::Running;
        instance.reachability = Reachability::Online;
        instance.health = Health::Healthy;
        self.persist_transition(&mut instance, LifecycleState::Running)?;
        self.retain_active_guard(actr_id, lifecycle_guard, active_guard);
        Ok(instance)
    }

    pub async fn archive(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        ensure_transition(&instance, LifecycleState::Archived)?;
        self.mark_offline(&mut instance, DesiredState::Archived);
        self.persist_transition(&mut instance, LifecycleState::Archived)?;
        self.release_active_guard(actr_id);
        Ok(instance)
    }

    pub async fn trash(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        ensure_transition(&instance, LifecycleState::Trashed)?;
        self.mark_offline(&mut instance, DesiredState::Stopped);
        instance.runtime_instance_id = self.invalidate_and_rotate().await?;
        self.persist_transition(&mut instance, LifecycleState::Trashed)?;
        self.release_active_guard(actr_id);
        Ok(instance)
    }

    /// Restores both Archived and Trashed instances without replacing identity.
    pub async fn restore(&self, actr_id: &str) -> Result<ServiceInstance, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        ensure_transition(&instance, LifecycleState::Stopped)?;
        self.mark_offline(&mut instance, DesiredState::Stopped);
        self.persist_transition(&mut instance, LifecycleState::Stopped)?;
        self.release_active_guard(actr_id);
        Ok(instance)
    }

    pub async fn migrate(
        &self,
        actr_id: &str,
        placement: Placement,
    ) -> Result<ServiceInstance, LifecycleError> {
        self.migrate_with(actr_id, placement, self.invalidate_and_rotate())
            .await
    }

    async fn migrate_with<F>(
        &self,
        actr_id: &str,
        placement: Placement,
        invalidate: F,
    ) -> Result<ServiceInstance, LifecycleError>
    where
        F: Future<Output = Result<String, LifecycleError>> + Send,
    {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        if instance.lifecycle_state != LifecycleState::Migrating {
            ensure_transition(&instance, LifecycleState::Migrating)?;
        }
        self.mark_offline(&mut instance, DesiredState::Stopped);
        // The destination is migration intent while the checkpoint is
        // Migrating. Persist it before the first suspension so the active
        // owner can resume the same durable operation after an interruption.
        instance.placement = placement;
        instance.runtime_location = placement.location().into();
        if instance.lifecycle_state != LifecycleState::Migrating {
            self.persist_transition(&mut instance, LifecycleState::Migrating)?;
        } else {
            self.persist(&mut instance)?;
        }
        instance.runtime_instance_id = invalidate.await?;
        self.persist_transition(&mut instance, LifecycleState::Stopped)?;
        self.release_active_guard(actr_id);
        Ok(instance)
    }

    pub async fn purge(&self, actr_id: &str) -> Result<InstanceTombstone, LifecycleError> {
        let operation_lock = self.operation_lock(format!("actr:{actr_id}"));
        let _guard = operation_lock.lock().await;
        let _lifecycle_guard = self.lock_operation()?;
        let _active_guard = self.lock_active_instance(actr_id)?;
        let mut instance = self.instance(actr_id)?;
        ensure_transition(&instance, LifecycleState::Deleting)?;
        self.mark_offline(&mut instance, DesiredState::Stopped);
        instance.credential_state = CredentialState::Revoked;
        self.persist_transition(&mut instance, LifecycleState::Deleting)?;
        instance.runtime_instance_id = self.invalidate_and_rotate().await?;
        self.persist(&mut instance)?;
        let result = self.finish_purge(instance).await;
        if result.is_ok() {
            self.release_active_guard(actr_id);
        }
        result
    }

    /// Upgrades are migrations: the replacement gets a new ActrId while the
    /// old instance is archived with its original identity and store intact.
    pub async fn upgrade(
        &self,
        actr_id: &str,
        mut request: CreateInstanceRequest,
    ) -> Result<UpgradeOutcome, LifecycleError> {
        let old = self.instance(actr_id)?;
        if request.realm_name != old.realm_name {
            return Err(LifecycleError::InvalidRequest(
                "a Program Release upgrade must retain the Realm".into(),
            ));
        }
        if program_eq(&request.program_release, &old.program_release) {
            return Err(LifecycleError::InvalidRequest(
                "an upgrade requires a different Program Release".into(),
            ));
        }
        if !matches!(
            old.lifecycle_state,
            LifecycleState::Running
                | LifecycleState::Suspended
                | LifecycleState::Stopped
                | LifecycleState::Archived
        ) {
            return Err(invalid_transition(&old, LifecycleState::Stopped));
        }
        if request.workspace.is_none() {
            request.workspace = old.workspace.clone();
        }
        if request.metadata.is_none() {
            request.metadata = old.metadata.clone();
        }
        if matches!(
            old.lifecycle_state,
            LifecycleState::Running | LifecycleState::Suspended
        ) {
            self.stop(actr_id).await?;
        }
        let upgraded = self.create(request).await?;
        if upgraded.actr_id == actr_id {
            return Err(LifecycleError::InvalidRequest(
                "an upgrade must allocate a new ActrId".into(),
            ));
        }
        let previous = if self.instance(actr_id)?.lifecycle_state == LifecycleState::Archived {
            self.instance(actr_id)?
        } else {
            self.archive(actr_id).await?
        };
        Ok(UpgradeOutcome { previous, upgraded })
    }

    pub async fn attach(
        &self,
        request: AttachRequest,
        channel: &VerifiedChannel,
    ) -> Result<AttachOutcome, LifecycleError> {
        let instance = self.instance(&request.service_actr_id)?;
        if instance.lifecycle_state != LifecycleState::Running {
            return Err(LifecycleError::NotAttachable {
                actr_id: instance.actr_id,
                state: instance.lifecycle_state,
            });
        }
        let sessions = self.inner.sessions.as_ref().ok_or_else(|| {
            LifecycleError::InvalidRequest("no InMemorySessionService is integrated".into())
        })?;
        Ok(sessions.attach(request, channel).await?)
    }

    /// Lifecycle eligibility only; session lease policy is enforced separately
    /// by InMemorySessionService. Suspended and Trashed therefore never Attach.
    pub fn attach_allowed(&self, actr_id: &str) -> Result<bool, LifecycleError> {
        Ok(self.instance(actr_id)?.lifecycle_state == LifecycleState::Running)
    }

    pub async fn session_status(&self, session_id: &str) -> Result<SessionStatus, LifecycleError> {
        let sessions = self.inner.sessions.as_ref().ok_or_else(|| {
            LifecycleError::InvalidRequest("no InMemorySessionService is integrated".into())
        })?;
        Ok(sessions.status(session_id).await?)
    }

    /// Converges durable transient states after a host/process crash. Running
    /// and Suspended cannot survive a process restart, so they become Stopped.
    /// Incomplete creation intents remain resumable by their idempotency key.
    pub async fn recover(&self) -> Result<(), LifecycleError> {
        // No manager may converge durable state while another manager is
        // creating, starting, or otherwise mutating the same root. Unlike a
        // marker file, this OS lock is released automatically on process death.
        let _recovery_guard = self.lock_recovery()?;
        for entry in fs::read_dir(self.inner.root.join("creation-intents"))? {
            let entry = entry?;
            if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "lock")
            {
                remove_if_exists(&entry.path())?;
            }
        }
        let services = self.inner.root.join("services");
        for entry in fs::read_dir(services)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            // The exclusive root lock proves this marker is not owned by a
            // live lifecycle operation in any manager or process.
            remove_if_exists(&entry.path().join(START_LOCK_FILE))?;
            let path = entry.path().join(INSTANCE_FILE);
            let Some(mut instance) = read_optional_json::<ServiceInstance>(&path)? else {
                continue;
            };
            self.validate_instance(&instance.actr_id.clone(), instance.clone())?;
            match instance.lifecycle_state {
                LifecycleState::Deleting => {
                    let mut instance = instance;
                    instance.runtime_instance_id = self.invalidate_and_rotate().await?;
                    self.persist(&mut instance)?;
                    self.finish_purge(instance).await?;
                }
                LifecycleState::Starting => {
                    self.mark_offline(&mut instance, DesiredState::Stopped);
                    instance.health = Health::Failed;
                    instance.runtime_instance_id = self.invalidate_and_rotate().await?;
                    self.persist_transition(&mut instance, LifecycleState::Stopped)?;
                }
                LifecycleState::Stopping | LifecycleState::Migrating => {
                    self.mark_offline(&mut instance, DesiredState::Stopped);
                    instance.runtime_instance_id = self.invalidate_and_rotate().await?;
                    self.persist_transition(&mut instance, LifecycleState::Stopped)?;
                }
                LifecycleState::Running | LifecycleState::Suspended => {
                    self.mark_offline(&mut instance, DesiredState::Stopped);
                    instance.runtime_instance_id = self.invalidate_and_rotate().await?;
                    instance.lifecycle_state = LifecycleState::Stopped;
                    self.persist(&mut instance)?;
                }
                LifecycleState::Creating
                | LifecycleState::Stopped
                | LifecycleState::Archived
                | LifecycleState::Trashed
                | LifecycleState::Deleted => {}
            }
        }
        Ok(())
    }

    fn mark_offline(&self, instance: &mut ServiceInstance, desired: DesiredState) {
        instance.desired_state = desired;
        instance.reachability = Reachability::Offline;
        instance.health = Health::Unknown;
        instance.attachment = AttachmentState::Idle;
    }

    async fn invalidate_and_rotate(&self) -> Result<String, LifecycleError> {
        let runtime_instance_id = fresh_runtime_instance_id();
        if let Some(sessions) = &self.inner.sessions {
            sessions.invalidate_all().await;
            sessions.restart(runtime_instance_id.clone()).await?;
        }
        Ok(runtime_instance_id)
    }

    async fn finish_purge(
        &self,
        instance: ServiceInstance,
    ) -> Result<InstanceTombstone, LifecycleError> {
        if instance.lifecycle_state != LifecycleState::Deleting {
            return Err(invalid_transition(&instance, LifecycleState::Deleted));
        }
        let dir = self.instance_dir(&instance.actr_id);
        for private_dir in PRIVATE_DIRECTORIES {
            remove_tree_if_exists(&dir.join(private_dir))?;
        }
        remove_if_exists(&dir.join("credential.json"))?;
        remove_if_exists(&dir.join("private.key"))?;
        remove_if_exists(&dir.join(START_LOCK_FILE))?;
        let tombstone = InstanceTombstone {
            schema_version: SCHEMA_VERSION,
            actr_id: instance.actr_id.clone(),
            actr_id_hash: instance.actr_id_hash.clone(),
            realm_name: instance.realm_name.clone(),
            runtime_instance_id: instance.runtime_instance_id.clone(),
            lifecycle_state: LifecycleState::Deleted,
            credential_state: CredentialState::Revoked,
            reason: TombstoneReason::Purged,
            recoverable: false,
            created_at_epoch_secs: instance.created_at_epoch_secs,
            updated_at_epoch_secs: now_epoch_secs(),
        };
        atomic_write_json(&dir.join(TOMBSTONE_FILE), &tombstone)?;
        remove_if_exists(&dir.join(INSTANCE_FILE))?;
        Ok(tombstone)
    }

    fn persist_transition(
        &self,
        instance: &mut ServiceInstance,
        next: LifecycleState,
    ) -> Result<(), LifecycleError> {
        ensure_transition(instance, next)?;
        instance.lifecycle_state = next;
        self.persist(instance)
    }

    fn persist(&self, instance: &mut ServiceInstance) -> Result<(), LifecycleError> {
        instance.updated_at_epoch_secs = now_epoch_secs();
        atomic_write_json(&self.instance_path(&instance.actr_id), instance)
    }
}

fn ensure_transition(
    instance: &ServiceInstance,
    next: LifecycleState,
) -> Result<(), LifecycleError> {
    if instance.lifecycle_state.can_transition_to(next) {
        Ok(())
    } else {
        Err(invalid_transition(instance, next))
    }
}

fn invalid_transition(instance: &ServiceInstance, next: LifecycleState) -> LifecycleError {
    LifecycleError::InvalidTransition {
        from: instance.lifecycle_state,
        to: next,
    }
}

fn required_actr_id(intent: &CreationIntent) -> Result<&str, LifecycleError> {
    intent.result_actr_id.as_deref().ok_or_else(|| {
        LifecycleError::InvalidRequest("creation intent has no allocated ActrId".into())
    })
}

fn required_runtime_id(intent: &CreationIntent) -> Result<&str, LifecycleError> {
    intent.runtime_instance_id.as_deref().ok_or_else(|| {
        LifecycleError::InvalidRequest("creation intent has no runtime instance ID".into())
    })
}

fn validate_create_request(request: &CreateInstanceRequest) -> Result<(), LifecycleError> {
    let invalid = |message: &str| LifecycleError::InvalidRequest(message.into());
    if request.idempotency_key.trim().is_empty() {
        return Err(invalid("idempotency_key must not be empty"));
    }
    if request.service_package_digest.trim().is_empty() {
        return Err(invalid("service_package_digest must not be empty"));
    }
    if request.realm_name.trim().is_empty()
        || !request.realm_name.contains('@')
        || request.realm_name.starts_with('@')
        || request.realm_name.ends_with('@')
        || request.realm_name.chars().any(char::is_whitespace)
    {
        return Err(invalid("realm_name must be a full Realm name"));
    }
    let program = &request.program_release;
    if program.publisher.trim().is_empty()
        || program.name.trim().is_empty()
        || program.version.trim().is_empty()
    {
        return Err(invalid("Program Release fields must not be empty"));
    }
    if request.workspace.as_ref().is_some_and(|workspace| {
        workspace.workspace_id.trim().is_empty()
            || workspace.provider.trim().is_empty()
            || workspace.locator.trim().is_empty()
    }) {
        return Err(invalid(
            "WorkspaceBinding identity/provider/locator required",
        ));
    }
    Ok(())
}

fn program_eq(left: &ProgramRelease, right: &ProgramRelease) -> bool {
    left.publisher == right.publisher && left.name == right.name && left.version == right.version
}

fn fresh_runtime_instance_id() -> String {
    format!("rtm_{}", Uuid::new_v4().simple())
}

/// Stable, path-safe SHA-256 representation of the complete ActrId.
pub fn actr_id_hash(actr_id: &str) -> String {
    Sha256::digest(actr_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read_optional_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, LifecycleError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn sync_dir(path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        let file = std::fs::OpenOptions::new()
            .read(true)
            // FlushFileBuffers requires GENERIC_WRITE, including for directory
            // handles opened with FILE_FLAG_BACKUP_SEMANTICS.
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        file.sync_all()
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::File::open(path)?.sync_all()
    }
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), LifecycleError> {
    let parent = path.parent().ok_or_else(|| {
        LifecycleError::InvalidRequest(format!("{} has no parent directory", path.display()))
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            LifecycleError::InvalidRequest(format!(
                "{} is not a valid JSON filename",
                path.display()
            ))
        })?;
    let temporary = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    let write_result = (|| -> Result<(), std::io::Error> {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        sync_dir(parent)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<(), std::io::Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_tree_if_exists(path: &Path) -> Result<(), std::io::Error> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn operation_lock_contention_returns_busy_on_the_current_executor() {
        let temp = tempfile::TempDir::new().unwrap();
        let service = LifecycleService::open(temp.path()).unwrap();
        let _recovery = service.lock_recovery().unwrap();

        // This runs on the current-thread runtime. A blocking shared-lock
        // acquisition would deadlock instead of returning this retryable error.
        assert!(matches!(
            service.stop("not-created").await.unwrap_err(),
            LifecycleError::ConcurrentLifecycleOperation
        ));
    }

    #[tokio::test]
    async fn interrupted_stop_is_resumable_by_the_active_owner() {
        let temp = tempfile::TempDir::new().unwrap();
        let service = LifecycleService::open(temp.path()).unwrap();
        let other = LifecycleService::open(temp.path()).unwrap();
        let created = service
            .create(CreateInstanceRequest {
                idempotency_key: "interrupted-stop".into(),
                package_sources: vec!["signed-catalog://actrium/documents/1.0.0".into()],
                program_release: ProgramRelease {
                    publisher: "actrium".into(),
                    name: "documents".into(),
                    version: "1.0.0".into(),
                },
                service_package_digest: "sha256:service-v1".into(),
                front_package_digest: None,
                privacy_contract_digest: None,
                realm_name: "notes@acme.com".into(),
                workspace: None,
                metadata: None,
                requested_permissions: Vec::new(),
            })
            .await
            .unwrap();
        let actr_id = created.actr_id;
        service.start(&actr_id).await.unwrap();

        let interrupted = tokio::spawn({
            let service = service.clone();
            let actr_id = actr_id.clone();
            async move {
                service
                    .stop_with(
                        &actr_id,
                        std::future::pending::<Result<String, LifecycleError>>(),
                    )
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if service.instance(&actr_id).unwrap().lifecycle_state == LifecycleState::Stopping {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the interrupted stop persists its Stopping checkpoint");
        interrupted.abort();
        let _ = interrupted.await;

        assert!(matches!(
            other.stop(&actr_id).await.unwrap_err(),
            LifecycleError::ConcurrentLifecycleOperation
        ));
        let stopped = service.stop(&actr_id).await.unwrap();
        assert_eq!(stopped.lifecycle_state, LifecycleState::Stopped);
        other.recover().await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_migration_is_resumable_by_the_active_owner() {
        let temp = tempfile::TempDir::new().unwrap();
        let service = LifecycleService::open(temp.path()).unwrap();
        let other = LifecycleService::open(temp.path()).unwrap();
        let created = service
            .create(CreateInstanceRequest {
                idempotency_key: "interrupted-migration".into(),
                package_sources: vec!["signed-catalog://actrium/documents/1.0.0".into()],
                program_release: ProgramRelease {
                    publisher: "actrium".into(),
                    name: "documents".into(),
                    version: "1.0.0".into(),
                },
                service_package_digest: "sha256:service-v1".into(),
                front_package_digest: None,
                privacy_contract_digest: None,
                realm_name: "notes@acme.com".into(),
                workspace: None,
                metadata: None,
                requested_permissions: Vec::new(),
            })
            .await
            .unwrap();
        let actr_id = created.actr_id;
        service.start(&actr_id).await.unwrap();

        let interrupted = tokio::spawn({
            let service = service.clone();
            let actr_id = actr_id.clone();
            async move {
                service
                    .migrate_with(
                        &actr_id,
                        Placement::Remote,
                        std::future::pending::<Result<String, LifecycleError>>(),
                    )
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let instance = service.instance(&actr_id).unwrap();
                if instance.lifecycle_state == LifecycleState::Migrating {
                    assert_eq!(instance.placement, Placement::Remote);
                    assert_eq!(instance.runtime_location, "remote");
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the interrupted migration persists its destination and checkpoint");
        interrupted.abort();
        let _ = interrupted.await;

        assert!(matches!(
            other
                .migrate(&actr_id, Placement::Remote)
                .await
                .unwrap_err(),
            LifecycleError::ConcurrentLifecycleOperation
        ));
        let stopped = service.migrate(&actr_id, Placement::Remote).await.unwrap();
        assert_eq!(stopped.lifecycle_state, LifecycleState::Stopped);
        assert_eq!(stopped.placement, Placement::Remote);
        other.recover().await.unwrap();
    }

    #[test]
    fn operation_lock_stripes_stay_bounded_and_preserve_key_identity() {
        let temp = tempfile::TempDir::new().unwrap();
        let service = LifecycleService::open(temp.path()).unwrap();
        let original = service.operation_lock("actr:stable".into());

        for index in 0..(OPERATION_LOCK_STRIPES * 4) {
            let key = format!("actr:key-{index}");
            let lock = service.operation_lock(key.clone());
            assert!(Arc::ptr_eq(&lock, &service.operation_lock(key)));
        }

        assert_eq!(service.inner.locks.len(), OPERATION_LOCK_STRIPES);
        assert!(Arc::ptr_eq(
            &original,
            &service.operation_lock("actr:stable".into())
        ));
    }
}
