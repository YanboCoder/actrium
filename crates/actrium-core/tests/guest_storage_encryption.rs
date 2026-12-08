#![cfg(all(target_os = "macos", feature = "guest-storage-sqlcipher"))]

#[path = "support/publisher_storage.rs"]
mod support;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;

use actr_protocol::KeyStatus::Active;
use actrium_core::{GuestLocalStorage, GuestLocalStorageError};
use serde_json::json;
use support::{accepted, key, origin, profile, resolved, stored};

const KEY: [u8; 32] = [42; 32];
const TEST_ORIGIN: &str = "plaintext-origin-marker";
const TEST_KEY: &str = "plaintext-key-marker";
const TEST_VALUE: &str = "plaintext-value-marker";

#[test]
fn encrypted_guest_database_persists_and_rejects_unkeyed_and_wrong_key_reads() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("guest.sqlite");
    let publisher = memory_publisher();
    let store = open(&path, &KEY, &publisher).unwrap();
    store
        .set_item(TEST_ORIGIN.into(), TEST_KEY.into(), TEST_VALUE.into())
        .unwrap();
    drop(store);

    let bytes = assert_no_plaintext(&path);
    let unkeyed = Command::new("/usr/bin/sqlite3")
        .arg("-readonly")
        .arg(&path)
        .arg("SELECT * FROM guest_local_storage")
        .output()
        .unwrap();
    assert!(!unkeyed.status.success());
    assert!(unkeyed.stdout.is_empty());
    assert!(matches!(
        open(&path, &[17; 32], &publisher),
        Err(GuestLocalStorageError::DatabaseUnlockFailed)
    ));
    assert_eq!(fs::read(&path).unwrap(), bytes);

    let store = open(&path, &KEY, &publisher).unwrap();
    assert_eq!(
        stored(&store, TEST_ORIGIN.into(), TEST_KEY).as_deref(),
        Some(TEST_VALUE)
    );
}

#[test]
fn concurrent_openers_can_create_the_same_encrypted_database() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("guest.sqlite");
    let publisher = memory_publisher();
    let ready = Barrier::new(4);
    thread::scope(|scope| {
        for index in 0..4 {
            let (path, publisher, ready) = (&path, &publisher, &ready);
            scope.spawn(move || {
                ready.wait();
                open(path, &KEY, publisher)
                    .unwrap()
                    .set_item(
                        TEST_ORIGIN.into(),
                        format!("item-{index}"),
                        TEST_VALUE.into(),
                    )
                    .unwrap();
            });
        }
    });
    let store = open(&path, &KEY, &publisher).unwrap();
    for index in 0..4 {
        assert_eq!(
            stored(&store, TEST_ORIGIN.into(), &format!("item-{index}")).as_deref(),
            Some(TEST_VALUE)
        );
    }
}

#[test]
fn encrypted_guest_storage_uses_the_original_publisher_trust() {
    let directory = tempfile::tempdir().unwrap();
    let publisher_path = directory.path().join("guest-local-storage.sqlite");
    let publisher = Arc::new(GuestLocalStorage::new(publisher_path.display().to_string()));
    let root = key(1);
    let signing_key = key(2);
    let identity = accepted(
        &publisher,
        profile(
            1,
            ("root", &root),
            &[("root", &root, Active)],
            &[(&signing_key, Active)],
            json!([]),
        ),
    );
    let publisher_bytes = fs::read(&publisher_path).unwrap();
    let guest_path = directory.path().join("guest.sqlite");
    let store = open(&guest_path, &KEY, &publisher).unwrap();
    let signed_origin = resolved(&store, origin(&signing_key, "counter"), &identity);
    store
        .set_item(signed_origin.clone(), TEST_KEY.into(), TEST_VALUE.into())
        .unwrap();
    assert_eq!(stored(&publisher, signed_origin, TEST_KEY), None);
    assert_eq!(fs::read(&publisher_path).unwrap(), publisher_bytes);
}

fn open(
    path: &Path,
    key: &[u8],
    publisher: &Arc<GuestLocalStorage>,
) -> Result<GuestLocalStorage, GuestLocalStorageError> {
    GuestLocalStorage::new_encrypted_split(
        path.display().to_string(),
        Arc::clone(publisher),
        key.to_vec(),
    )
}

fn memory_publisher() -> Arc<GuestLocalStorage> {
    Arc::new(GuestLocalStorage::new(":memory:".into()))
}

fn assert_no_plaintext(path: &Path) -> Vec<u8> {
    let bytes = fs::read(path).unwrap();
    assert!(bytes.len() >= 4096);
    for marker in [TEST_ORIGIN, TEST_KEY, TEST_VALUE, "guest_local_storage"] {
        assert!(
            !bytes
                .windows(marker.len())
                .any(|part| part == marker.as_bytes())
        );
    }
    bytes
}
