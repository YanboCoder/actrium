use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use thiserror::Error;

#[cfg(all(target_os = "macos", feature = "guest-storage-sqlcipher"))]
mod encryption;

const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) const MAX_KEY_BYTES: usize = 1024;
pub(crate) const MAX_VALUE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_ORIGIN_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_ORIGIN_ENTRIES: usize = 1024;

#[derive(Debug, Error)]
pub enum GuestLocalStorageError {
    #[error("Local storage keys are limited to 1024 UTF-8 bytes.")]
    InvalidKey,
    #[error("Local storage values are limited to 64 KiB.")]
    InvalidValue,
    #[error("The application has exceeded its local storage quota.")]
    QuotaExceeded,
    #[error("Local storage database operation failed: {0}")]
    DatabaseFailure(String),
    #[error("Publisher verification failed: {0}")]
    InvalidPublisher(String),
    #[error("The Publisher identity changed without a verified rotation chain.")]
    IdentityChanged,
    #[error(
        "Existing storage has no verified Publisher history and requires explicit migration approval."
    )]
    MigrationRequired,
    #[error("Storage migration failed: {0}")]
    MigrationConflict(String),
    #[error("Local storage changed before the replacement could be saved.")]
    Conflict,
    #[error("The local storage request deadline expired.")]
    ExpiredBeforeStart,
    #[error("Local storage database encryption is unavailable.")]
    EncryptionUnavailable,
    #[error("The local storage database could not be unlocked.")]
    DatabaseUnlockFailed,
}

impl From<rusqlite::Error> for GuestLocalStorageError {
    fn from(error: rusqlite::Error) -> Self {
        database_failure(error)
    }
}

/// Owns a lazily opened SQLite connection for one local profile.
pub struct GuestLocalStorage {
    path: PathBuf,
    publisher: Option<Arc<GuestLocalStorage>>,
    connection: Mutex<Option<Connection>>,
}

#[derive(Clone)]
pub struct GuestLocalStorageItem {
    pub key: String,
    pub value: String,
}

pub trait GuestLocalStorageDeadline: Send + Sync {
    fn expired(&self) -> bool;
}

pub enum GuestLocalStorageMutation {
    Set {
        key: String,
        value: String,
    },
    Remove {
        key: String,
    },
    Replace {
        key: String,
        expected: Option<String>,
        remove: Vec<String>,
        set: Vec<GuestLocalStorageItem>,
    },
}

impl GuestLocalStorageMutation {
    pub(crate) fn validate(&self) -> Result<(), GuestLocalStorageError> {
        match self {
            Self::Set { key, value } => {
                validate_key(key)?;
                validate_value(value)
            }
            Self::Remove { key } => validate_key(key),
            Self::Replace {
                key,
                expected,
                remove,
                set,
            } => {
                validate_key(key)?;
                for key in remove.iter().chain(set.iter().map(|item| &item.key)) {
                    validate_key(key)?;
                }
                for value in expected.iter().chain(set.iter().map(|item| &item.value)) {
                    validate_value(value)?;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn apply(
        self,
        connection: &Connection,
        origin: &str,
    ) -> Result<(), GuestLocalStorageError> {
        match self {
            Self::Set { key, value } => upsert_item(connection, origin, &key, &value),
            Self::Remove { key } => delete_item(connection, origin, &key),
            Self::Replace {
                key,
                expected,
                remove,
                set,
            } => replace_values(connection, origin, &key, expected, remove, set),
        }
    }
}

impl GuestLocalStorage {
    pub fn new(path: String) -> Self {
        Self {
            path: path.into(),
            publisher: None,
            connection: Mutex::new(None),
        }
    }

    /// Store Guest values separately while using the existing Publisher trust database.
    pub fn new_split(path: String, publisher: Arc<GuestLocalStorage>) -> Self {
        Self {
            publisher: Some(publisher),
            ..Self::new(path)
        }
    }

    pub fn new_encrypted_split(
        path: String,
        publisher: Arc<GuestLocalStorage>,
        key: Vec<u8>,
    ) -> Result<Self, GuestLocalStorageError> {
        #[cfg(all(target_os = "macos", feature = "guest-storage-sqlcipher"))]
        {
            let mut store = Self::new_split(path, publisher);
            let connection = encryption::open(&store.path, key)?;
            store.initialize(&connection)?;
            store.connection = Mutex::new(Some(connection));
            Ok(store)
        }
        #[cfg(not(all(target_os = "macos", feature = "guest-storage-sqlcipher")))]
        {
            let _ = (path, publisher, key);
            Err(GuestLocalStorageError::EncryptionUnavailable)
        }
    }

    pub fn get_item(
        &self,
        origin: String,
        key: String,
    ) -> Result<Option<String>, GuestLocalStorageError> {
        validate_key(&key)?;
        self.with_connection(|connection| {
            Ok(connection
                .query_row(
                    "SELECT value FROM guest_local_storage WHERE origin = ?1 AND key = ?2",
                    params![origin, key],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn set_item(
        &self,
        origin: String,
        key: String,
        value: String,
    ) -> Result<(), GuestLocalStorageError> {
        self.mutate(&origin, GuestLocalStorageMutation::Set { key, value })
    }

    pub fn remove_item(&self, origin: String, key: String) -> Result<(), GuestLocalStorageError> {
        self.mutate(&origin, GuestLocalStorageMutation::Remove { key })
    }

    pub fn replace_items(
        &self,
        origin: String,
        key: String,
        expected: Option<String>,
        remove: Vec<String>,
        set: Vec<GuestLocalStorageItem>,
    ) -> Result<(), GuestLocalStorageError> {
        self.mutate(
            &origin,
            GuestLocalStorageMutation::Replace {
                key,
                expected,
                remove,
                set,
            },
        )
    }

    fn mutate(
        &self,
        origin: &str,
        mutation: GuestLocalStorageMutation,
    ) -> Result<(), GuestLocalStorageError> {
        mutation.validate()?;
        self.with_connection(|connection| {
            if matches!(&mutation, GuestLocalStorageMutation::Replace { .. }) {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                mutation.apply(&transaction, origin)?;
                transaction.commit()?;
            } else {
                mutation.apply(connection, origin)?;
            }
            Ok(())
        })
    }

    fn open(&self) -> rusqlite::Result<Connection> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        self.initialize(&connection)?;
        Ok(connection)
    }

    fn initialize(&self, connection: &Connection) -> rusqlite::Result<()> {
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS guest_local_storage (
                origin TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                size INTEGER NOT NULL,
                PRIMARY KEY (origin, key)
            ) WITHOUT ROWID",
        )?;
        if self.publisher.is_none() {
            crate::publisher_storage::initialize_trust(connection)?;
        }
        crate::publisher_storage::initialize_storage(connection)
    }

    pub(crate) fn with_publisher_connection<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, GuestLocalStorageError>,
    ) -> Result<T, GuestLocalStorageError> {
        let mut trust = self;
        while let Some(publisher) = trust.publisher.as_deref() {
            trust = publisher;
        }
        trust.with_connection(operation)
    }

    pub(crate) fn read_publisher<T>(
        &self,
        operation: impl FnOnce(&Connection) -> Result<T, GuestLocalStorageError>,
    ) -> Result<T, GuestLocalStorageError> {
        self.with_publisher_connection(|connection| {
            let trust = connection.transaction()?;
            let result = operation(&trust)?;
            trust.commit()?;
            Ok(result)
        })
    }

    pub(crate) fn with_storage_transaction<Trust, T>(
        &self,
        behavior: TransactionBehavior,
        read_trust: impl FnOnce(&Connection) -> Result<Trust, GuestLocalStorageError>,
        operation: impl FnOnce(&Connection, Trust) -> Result<T, GuestLocalStorageError>,
    ) -> Result<T, GuestLocalStorageError> {
        self.with_connection(|connection| {
            let storage = connection.transaction_with_behavior(behavior)?;
            // In split mode, release the trust read before Guest data work.
            // Guest work authorized by this snapshot may finish after a later revocation.
            let trust = if self.publisher.is_some() {
                self.read_publisher(read_trust)?
            } else {
                read_trust(&storage)?
            };
            let result = operation(&storage, trust)?;
            storage.commit()?;
            Ok(result)
        })
    }

    pub(crate) fn with_connection<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, GuestLocalStorageError>,
    ) -> Result<T, GuestLocalStorageError> {
        let mut slot = self.connection.lock().map_err(|_| {
            GuestLocalStorageError::DatabaseFailure("connection lock is poisoned".into())
        })?;
        let connection = match &mut *slot {
            Some(connection) => connection,
            None => slot.insert(self.open().map_err(database_failure)?),
        };
        operation(connection)
    }
}

fn upsert_item(
    connection: &Connection,
    origin: &str,
    key: &str,
    value: &str,
) -> Result<(), GuestLocalStorageError> {
    let size = key.len() + value.len();
    // The quota check and the write share one statement, including across connections.
    let changed = connection.execute(
        "INSERT INTO guest_local_storage (origin, key, value, size)
         SELECT ?1, ?2, ?3, ?4
         FROM (
             SELECT COALESCE(SUM(size), 0) AS total,
                    COALESCE(MAX(CASE WHEN key = ?2 THEN size END), 0) AS previous,
                    COUNT(*) AS entries,
                    COALESCE(MAX(key = ?2), 0) AS replacing
             FROM guest_local_storage WHERE origin = ?1
         )
         WHERE total - previous + ?4 <= ?5 AND (entries < ?6 OR replacing)
         ON CONFLICT (origin, key) DO UPDATE SET value = excluded.value, size = excluded.size",
        params![
            origin,
            key,
            value,
            size,
            MAX_ORIGIN_BYTES,
            MAX_ORIGIN_ENTRIES
        ],
    )?;
    if changed == 0 {
        return Err(GuestLocalStorageError::QuotaExceeded);
    }
    Ok(())
}

fn delete_item(
    connection: &Connection,
    origin: &str,
    key: &str,
) -> Result<(), GuestLocalStorageError> {
    connection.execute(
        "DELETE FROM guest_local_storage WHERE origin = ?1 AND key = ?2",
        params![origin, key],
    )?;
    Ok(())
}

fn replace_values(
    connection: &Connection,
    origin: &str,
    key: &str,
    expected: Option<String>,
    remove: Vec<String>,
    set: Vec<GuestLocalStorageItem>,
) -> Result<(), GuestLocalStorageError> {
    let current: Option<String> = connection
        .query_row(
            "SELECT value FROM guest_local_storage WHERE origin = ?1 AND key = ?2",
            params![origin, key],
            |row| row.get(0),
        )
        .optional()?;
    if current != expected {
        return Err(GuestLocalStorageError::Conflict);
    }
    for key in remove {
        delete_item(connection, origin, &key)?;
    }
    for GuestLocalStorageItem { key, value } in set {
        let size = key.len() + value.len();
        connection.execute(
            "INSERT INTO guest_local_storage (origin, key, value, size) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (origin, key) DO UPDATE SET value = excluded.value, size = excluded.size",
            params![origin, key, value, size],
        )?;
    }
    enforce_quota(connection, origin)
}

fn validate_value(value: &str) -> Result<(), GuestLocalStorageError> {
    if value.len() > MAX_VALUE_BYTES {
        return Err(GuestLocalStorageError::InvalidValue);
    }
    Ok(())
}

fn enforce_quota(connection: &Connection, origin: &str) -> Result<(), GuestLocalStorageError> {
    let (bytes, entries): (usize, usize) = connection.query_row(
        "SELECT COALESCE(SUM(size), 0), COUNT(*) FROM guest_local_storage WHERE origin = ?1",
        [origin],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if bytes > MAX_ORIGIN_BYTES || entries > MAX_ORIGIN_ENTRIES {
        return Err(GuestLocalStorageError::QuotaExceeded);
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<(), GuestLocalStorageError> {
    if key.len() > MAX_KEY_BYTES {
        return Err(GuestLocalStorageError::InvalidKey);
    }
    Ok(())
}

fn database_failure(error: rusqlite::Error) -> GuestLocalStorageError {
    GuestLocalStorageError::DatabaseFailure(error.to_string())
}

#[cfg(test)]
mod split_tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::thread;

    use actr_protocol::KeyStatus::Active;
    use ed25519_dalek::SigningKey;
    use serde_json::json;

    use crate::publisher_test_support::{accepted, key, origin, profile};

    use super::*;

    type GuestLockSignals = (Sender<()>, Receiver<()>);

    thread_local! {
        static GUEST_BUSY: RefCell<Option<GuestLockSignals>> = const { RefCell::new(None) };
    }

    #[test]
    fn waiting_for_a_guest_transaction_does_not_lock_publisher_writes() {
        let directory = tempfile::tempdir().unwrap();
        let publisher_path = directory.path().join("guest-local-storage.sqlite");
        let guest_path = directory.path().join("guest-storage.sqlite");
        let publisher = Arc::new(GuestLocalStorage::new(publisher_path.display().to_string()));
        publisher.get_item("unused".into(), "key".into()).unwrap();
        let guest = GuestLocalStorage::new_split(guest_path.display().to_string(), publisher);
        let publisher_writer = Connection::open(publisher_path).unwrap();
        publisher_writer.busy_timeout(Duration::ZERO).unwrap();

        let request = || {
            guest.resolve_signed_origin(
                origin(&key(3), "counter"),
                Some("stored-identity".into()),
                None,
            )
        };
        let result = while_guest_write_waits(&guest, &guest_path, request, || {
            publisher_writer
                .execute_batch("BEGIN IMMEDIATE; ROLLBACK")
                .expect("Publisher write was blocked by the Guest lock");
        });
        assert!(matches!(
            result,
            Err(GuestLocalStorageError::InvalidPublisher(_))
        ));
    }

    #[test]
    fn publisher_revocation_denies_mutations_waiting_for_the_guest_write_lock() {
        for mutation in [
            GuestLocalStorageMutation::Set {
                key: "theme".into(),
                value: "revoked-write".into(),
            },
            GuestLocalStorageMutation::Remove {
                key: "theme".into(),
            },
            GuestLocalStorageMutation::Replace {
                key: "theme".into(),
                expected: Some("before".into()),
                remove: vec![],
                set: vec![GuestLocalStorageItem {
                    key: "theme".into(),
                    value: "revoked-write".into(),
                }],
            },
        ] {
            let directory = tempfile::tempdir().unwrap();
            let guest = SignedGuest::new(directory.path());
            let result = guest.write_after_guest_wait(mutation, Deadline::default(), || {
                let replacement = signed_profile(2, &key(1), &key(3));
                assert_eq!(accepted(&guest.publisher, replacement), guest.identity);
            });
            let saved = guest.saved_value();
            assert!(
                matches!(result, Err(GuestLocalStorageError::InvalidPublisher(_))),
                "expected revoked access, got {result:?}; stored value: {saved:?}",
            );
            assert_eq!(saved.as_deref(), Some("before"));
        }
    }

    #[test]
    fn a_signed_write_expiring_while_waiting_for_the_guest_lock_preserves_data() {
        let directory = tempfile::tempdir().unwrap();
        let guest = SignedGuest::new(directory.path());
        let deadline = Deadline::default();
        let result = guest.write_after_guest_wait(
            GuestLocalStorageMutation::Remove {
                key: "theme".into(),
            },
            deadline.clone(),
            || deadline.0.store(true, Ordering::Relaxed),
        );
        assert!(matches!(
            result,
            Err(GuestLocalStorageError::ExpiredBeforeStart)
        ));
        assert_eq!(guest.saved_value().as_deref(), Some("before"));
    }

    #[test]
    fn split_publisher_methods_use_original_trust_without_opening_guest_storage() {
        let directory = tempfile::tempdir().unwrap();
        let publisher_path = directory
            .path()
            .join("guest-local-storage.sqlite")
            .display()
            .to_string();
        let publisher = Arc::new(GuestLocalStorage::new(publisher_path));
        let identity = accepted(&publisher, signed_profile(1, &key(1), &key(2)));
        let guest_path = directory.path().join("guest-storage.sqlite");
        let guest =
            GuestLocalStorage::new_split(guest_path.display().to_string(), Arc::clone(&publisher));
        let domain = "publisher.example";

        let pins = guest.accepted_publisher_pins(domain.into()).unwrap();
        assert_eq!(
            pins,
            publisher.accepted_publisher_pins(domain.into()).unwrap()
        );
        let profiles = guest.accepted_publishers(vec![domain.into()]).unwrap();
        assert_eq!(
            profiles[0].storage_identity.as_deref(),
            Some(identity.as_str())
        );

        assert_eq!(
            accepted(&guest, signed_profile(2, &key(1), &key(3))),
            identity
        );
        let rotated = publisher.accepted_publishers(vec![domain.into()]).unwrap();
        assert_eq!(
            rotated[0].package_signing_keys[0].public_key_base64,
            crate::publisher_test_support::public(&key(3))
        );
        assert!(!guest_path.exists());
    }

    #[test]
    fn publisher_revocation_denies_a_read_waiting_for_an_exclusive_guest_lock() {
        let directory = tempfile::tempdir().unwrap();
        let guest = SignedGuest::new(directory.path());
        let request = || {
            guest.store.read_authorized(
                guest.bound.clone(),
                guest.principal.clone(),
                guest.identity.clone(),
                "theme".into(),
                Box::new(Deadline::default()),
            )
        };
        let result = while_guest_locked(
            &guest.store,
            &guest.path,
            TransactionBehavior::Exclusive,
            request,
            |blocker| {
                let replacement = signed_profile(2, &key(1), &key(3));
                assert_eq!(accepted(&guest.publisher, replacement), guest.identity);
                blocker.execute(
                    "UPDATE guest_local_storage SET value = ?1, size = length(key) + length(?1) WHERE origin = ?2 AND key = ?3",
                    params!["after-revocation", guest.bound, "theme"],
                ).unwrap();
            },
        );
        assert!(
            matches!(result, Err(GuestLocalStorageError::InvalidPublisher(_))),
            "expected revoked access, got {result:?}",
        );
        let current = guest
            .store
            .read_authorized(
                guest.bound,
                origin(&key(3), "counter"),
                guest.identity,
                "theme".into(),
                Box::new(Deadline::default()),
            )
            .unwrap();
        assert_eq!(current.as_deref(), Some("after-revocation"));
    }

    #[derive(Clone, Default)]
    struct Deadline(Arc<AtomicBool>);

    impl GuestLocalStorageDeadline for Deadline {
        fn expired(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    struct SignedGuest {
        store: GuestLocalStorage,
        path: PathBuf,
        publisher: GuestLocalStorage,
        identity: String,
        principal: String,
        bound: String,
    }

    impl SignedGuest {
        fn new(directory: &Path) -> Self {
            let publisher_path = directory
                .join("guest-local-storage.sqlite")
                .display()
                .to_string();
            let trust = Arc::new(GuestLocalStorage::new(publisher_path.clone()));
            let publisher = GuestLocalStorage::new(publisher_path);
            let identity = accepted(&trust, signed_profile(1, &key(1), &key(2)));
            let path = directory.join("guest-storage.sqlite");
            let store = GuestLocalStorage::new_split(path.display().to_string(), trust);
            let principal = origin(&key(2), "counter");
            let bound = store
                .resolve_signed_origin(principal.clone(), Some(identity.clone()), None)
                .unwrap();
            store
                .set_item(bound.clone(), "theme".into(), "before".into())
                .unwrap();
            Self {
                store,
                path,
                publisher,
                identity,
                principal,
                bound,
            }
        }

        fn write_after_guest_wait(
            &self,
            mutation: GuestLocalStorageMutation,
            deadline: Deadline,
            while_waiting: impl FnOnce(),
        ) -> Result<(), GuestLocalStorageError> {
            while_guest_write_waits(
                &self.store,
                &self.path,
                || {
                    self.store.write_authorized(
                        self.bound.clone(),
                        self.principal.clone(),
                        self.identity.clone(),
                        mutation,
                        Box::new(deadline),
                    )
                },
                while_waiting,
            )
        }

        fn saved_value(&self) -> Option<String> {
            self.store
                .get_item(self.bound.clone(), "theme".into())
                .unwrap()
        }
    }

    fn signed_profile(sequence: u64, root: &SigningKey, signer: &SigningKey) -> String {
        profile(
            sequence,
            ("root", root),
            &[("root", root, Active)],
            &[(signer, Active)],
            json!([]),
        )
    }

    fn while_guest_write_waits<T: Send>(
        guest: &GuestLocalStorage,
        path: &Path,
        request: impl FnOnce() -> T + Send,
        while_waiting: impl FnOnce(),
    ) -> T {
        while_guest_locked(guest, path, TransactionBehavior::Immediate, request, |_| {
            while_waiting()
        })
    }

    fn while_guest_locked<T: Send>(
        guest: &GuestLocalStorage,
        path: &Path,
        behavior: TransactionBehavior,
        request: impl FnOnce() -> T + Send,
        while_waiting: impl FnOnce(&Connection),
    ) -> T {
        guest
            .with_connection(|connection| Ok(connection.busy_handler(Some(wait_while_guest_busy))?))
            .unwrap();
        let mut blocker = Connection::open(path).unwrap();
        let transaction = blocker.transaction_with_behavior(behavior).unwrap();
        let (waiting, wait_for_guest) = channel();
        let (resume_guest, resume) = channel();
        thread::scope(|scope| {
            let pending = scope.spawn(move || {
                GUEST_BUSY.set(Some((waiting, resume)));
                request()
            });
            wait_for_guest.recv_timeout(Duration::from_secs(5)).unwrap();
            while_waiting(&transaction);
            transaction.commit().unwrap();
            resume_guest.send(()).unwrap();
            pending.join().unwrap()
        })
    }

    fn wait_while_guest_busy(_: i32) -> bool {
        let Some((waiting, resume)) = GUEST_BUSY.take() else {
            return false;
        };
        waiting.send(()).is_ok() && resume.recv_timeout(Duration::from_secs(5)).is_ok()
    }
}
