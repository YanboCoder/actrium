#[path = "support/publisher_storage.rs"]
mod support;

use std::sync::Arc;

use actr_protocol::KeyStatus::Active;
use actrium_core::{GuestLocalStorage, GuestLocalStorageError};
use ed25519_dalek::SigningKey;
use rusqlite::Connection;
use serde_json::json;
use support::{accepted, key, origin, profile, resolved, stored};

#[test]
fn a_split_guest_store_uses_existing_trust_and_starts_empty() {
    let directory = tempfile::tempdir().unwrap();
    let legacy_path = directory.path().join("guest-local-storage.sqlite");
    let guest_path = directory.path().join("guest-storage.sqlite");
    let publisher = Arc::new(GuestLocalStorage::new(legacy_path.display().to_string()));
    let (root, first_key, second_key) = (key(1), key(2), key(3));
    let identity = accepted(&publisher, signed_profile(1, &root, &first_key));
    let program = origin(&first_key, "counter");
    let canonical = resolved(&publisher, program.clone(), &identity);
    publisher
        .set_item(canonical.clone(), "theme".into(), "legacy".into())
        .unwrap();

    let guest =
        GuestLocalStorage::new_split(guest_path.display().to_string(), Arc::clone(&publisher));
    assert_eq!(resolved(&guest, program.clone(), &identity), canonical);
    assert_eq!(stored(&guest, canonical.clone(), "theme"), None);
    guest
        .set_item(canonical.clone(), "theme".into(), "new".into())
        .unwrap();
    assert_eq!(
        stored(&publisher, canonical.clone(), "theme").as_deref(),
        Some("legacy")
    );

    assert_eq!(
        accepted(&publisher, signed_profile(2, &root, &second_key)),
        identity
    );
    assert!(matches!(
        guest.resolve_signed_origin(program, Some(identity.clone()), None),
        Err(GuestLocalStorageError::InvalidPublisher(_))
    ));
    let reopened = GuestLocalStorage::new_split(guest_path.display().to_string(), publisher);
    assert_eq!(
        resolved(&reopened, origin(&second_key, "counter"), &identity),
        canonical
    );
    assert_eq!(
        stored(&reopened, canonical, "theme").as_deref(),
        Some("new")
    );
}

#[test]
fn guest_crud_never_opens_the_publisher_file() {
    let directory = tempfile::tempdir().unwrap();
    let publisher_path = directory.path().join("guest-local-storage.sqlite");
    let publisher = Arc::new(GuestLocalStorage::new(publisher_path.display().to_string()));
    let guest_path = directory.path().join("guest-storage.sqlite");
    let guest = GuestLocalStorage::new_split(guest_path.display().to_string(), publisher);
    guest
        .set_item("local".into(), "theme".into(), "dark".into())
        .unwrap();
    assert_eq!(
        stored(&guest, "local".into(), "theme").as_deref(),
        Some("dark")
    );
    assert!(!publisher_path.exists());
    assert_eq!(
        tables(&guest_path),
        [
            "guest_local_storage",
            "guest_storage_copies",
            "guest_storage_programs"
        ]
    );
}

#[test]
fn a_signed_guest_can_adopt_old_signer_data_within_the_new_store() {
    let directory = tempfile::tempdir().unwrap();
    let publisher = Arc::new(GuestLocalStorage::new(":memory:".into()));
    let guest_path = directory.path().join("guest-storage.sqlite");
    let guest =
        GuestLocalStorage::new_split(guest_path.display().to_string(), Arc::clone(&publisher));
    let (root, signer) = (key(1), key(2));
    let identity = accepted(&publisher, signed_profile(1, &root, &signer));
    let principal = origin(&signer, "counter");
    guest
        .set_item(principal.clone(), "theme".into(), "dark".into())
        .unwrap();

    let approval = guest
        .storage_migration_token(principal.clone(), identity.clone())
        .unwrap();
    assert!(approval.is_some());
    let canonical = guest
        .resolve_signed_origin(principal, Some(identity), approval)
        .unwrap();

    assert_eq!(
        stored(&guest, canonical.clone(), "theme").as_deref(),
        Some("dark")
    );
    assert_eq!(stored(&publisher, canonical, "theme"), None);
}

#[test]
fn checking_a_bound_origin_observes_revocation_without_opening_guest_storage() {
    let directory = tempfile::tempdir().unwrap();
    let guest_path = directory.path().join("guest-storage.sqlite");
    let trust_path = directory
        .path()
        .join("guest-local-storage.sqlite")
        .display()
        .to_string();
    let publisher = Arc::new(GuestLocalStorage::new(trust_path.clone()));
    let publisher_updater = GuestLocalStorage::new(trust_path);
    let guest =
        GuestLocalStorage::new_split(guest_path.display().to_string(), Arc::clone(&publisher));
    let (root, original, current) = (key(1), key(2), key(3));
    let identity = accepted(&publisher, signed_profile(1, &root, &original));
    let expected = format!("publisher:{identity}:publisher.example/counter");
    assert_eq!(
        guest
            .authorized_signed_origin(origin(&original, "counter"), Some(identity.clone()))
            .unwrap(),
        expected
    );

    assert_eq!(
        accepted(&publisher_updater, signed_profile(2, &root, &current)),
        identity
    );
    assert!(matches!(
        guest.authorized_signed_origin(origin(&original, "counter"), Some(identity.clone())),
        Err(GuestLocalStorageError::InvalidPublisher(_))
    ));
    assert_eq!(
        guest
            .authorized_signed_origin(origin(&current, "counter"), Some(identity))
            .unwrap(),
        expected
    );
    assert!(!guest_path.exists());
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

fn tables(path: &std::path::Path) -> Vec<String> {
    let connection = Connection::open(path).unwrap();
    let mut query = connection
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap();
    query
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
