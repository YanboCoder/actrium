#![cfg(feature = "dynclib-engine")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use actr_hyper::test_support::inspect_workload_package;
use actr_hyper::{BinaryKind, Hyper, HyperConfig, StaticTrust, WorkloadPackage};
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use sha2::Digest;
use std::sync::Arc;
use tempfile::TempDir;

fn fixture_so_path() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture_dir = manifest_dir.join("tests/dynclib_actr_fixture");

    let status = Command::new("cargo")
        .args(["build"])
        .current_dir(&fixture_dir)
        .status()
        .expect("failed to build dynclib fixture");
    assert!(status.success(), "dynclib fixture build failed");

    let target_dir = manifest_dir.join("../../target/core-hyper-tests-dynclib-actr-fixture/debug");
    if cfg!(target_os = "linux") {
        target_dir.join("libdynclib_actr_fixture.so")
    } else if cfg!(target_os = "macos") {
        target_dir.join("libdynclib_actr_fixture.dylib")
    } else {
        target_dir.join("dynclib_actr_fixture.dll")
    }
}

fn dynclib_suffix() -> &'static str {
    if cfg!(target_os = "linux") {
        ".so"
    } else if cfg!(target_os = "macos") {
        ".dylib"
    } else if cfg!(target_os = "windows") {
        ".dll"
    } else {
        ".dynlib"
    }
}

fn build_dynclib_package(binary: &[u8], signing_key: &SigningKey) -> Vec<u8> {
    let mut manifest = actr_pack::ActrPackageManifest::from_toml(include_str!(
        "../../actr-pack/tests/fixtures/registration-v2.toml"
    ))
    .unwrap();
    manifest.workload.profile = "actr.native/1".into();
    manifest.workload.entry = format!("bin/actr{}", dynclib_suffix());
    manifest.files[0].path = manifest.workload.entry.clone();
    manifest.files[0].media_type = "application/octet-stream".into();
    actr_pack::pack_actr_package(&actr_pack::ActrPackOptions {
        payloads: [(manifest.workload.entry.clone(), binary.to_vec())].into(),
        manifest,
        signing_key: signing_key.clone(),
    })
    .unwrap()
}

fn dev_config_with_key(dir: &TempDir, verifying_key: &ed25519_dalek::VerifyingKey) -> HyperConfig {
    HyperConfig::new(
        dir.path(),
        Arc::new(StaticTrust::new(verifying_key.to_bytes()).unwrap()),
    )
}

fn v2_cache_path(data_dir: &Path, binary_hash: &[u8; 32]) -> PathBuf {
    data_dir.join("dynclib-cache").join("v2").join(format!(
        "{}{}",
        hex::encode(binary_hash),
        dynclib_suffix()
    ))
}

#[tokio::test]
async fn dynclib_cache_is_created_on_first_load() {
    let signing_key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let verifying_key = signing_key.verifying_key();
    let dylib_bytes = fs::read(fixture_so_path()).unwrap();
    let package = WorkloadPackage::new(build_dynclib_package(&dylib_bytes, &signing_key));

    let dir = TempDir::new().unwrap();
    let hyper = Hyper::new(dev_config_with_key(&dir, &verifying_key))
        .await
        .unwrap();

    let first = inspect_workload_package(&hyper, &package).await.unwrap();
    assert_eq!(first.binary_kind, BinaryKind::DynClib);
    let binary_hash = sha2::Sha256::digest(&dylib_bytes).into();
    let cache_file = v2_cache_path(dir.path(), &binary_hash);
    assert_eq!(fs::read(&cache_file).unwrap(), dylib_bytes);
}

#[tokio::test]
async fn dynclib_cache_rebuilds_after_corruption() {
    let signing_key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let verifying_key = signing_key.verifying_key();
    let dylib_bytes = fs::read(fixture_so_path()).unwrap();
    let package = WorkloadPackage::new(build_dynclib_package(&dylib_bytes, &signing_key));

    let dir = TempDir::new().unwrap();
    let hyper = Hyper::new(dev_config_with_key(&dir, &verifying_key))
        .await
        .unwrap();
    let binary_hash = sha2::Sha256::digest(&dylib_bytes).into();
    let cache_file = v2_cache_path(dir.path(), &binary_hash);
    fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    fs::write(&cache_file, b"corrupted dynclib bytes").unwrap();

    let loaded = inspect_workload_package(&hyper, &package).await.unwrap();
    assert_eq!(loaded.binary_kind, BinaryKind::DynClib);
    assert_eq!(fs::read(&cache_file).unwrap(), dylib_bytes);
}

#[tokio::test]
async fn v2_native_package_loads_with_default_config_and_repairs_cache() {
    use actr_pack::{ActrPackOptions, ActrPackageManifest};
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    let signing_key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let dylib_bytes = fs::read(fixture_so_path()).unwrap();
    let mut manifest = ActrPackageManifest::from_toml(include_str!(
        "../../actr-pack/tests/fixtures/registration-v2.toml"
    ))
    .unwrap();
    manifest.workload.profile = "actr.native/1".into();
    manifest.workload.entry = format!("bin/actr{}", dynclib_suffix());
    manifest.files[0].path = manifest.workload.entry.clone();
    manifest.files[0].media_type = "application/octet-stream".into();
    let package = WorkloadPackage::new(
        actr_pack::pack_actr_package(&ActrPackOptions {
            payloads: BTreeMap::from([(manifest.workload.entry.clone(), dylib_bytes.clone())]),
            manifest,
            signing_key: signing_key.clone(),
        })
        .unwrap(),
    );
    let dir = TempDir::new().unwrap();
    let hyper = Hyper::new(dev_config_with_key(&dir, &signing_key.verifying_key()))
        .await
        .unwrap();
    let binary_hash: [u8; 32] = Sha256::digest(&dylib_bytes).into();
    let cache_file = v2_cache_path(dir.path(), &binary_hash);

    // A same-length corrupt cache must never be passed to the native loader.
    fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    fs::write(&cache_file, vec![0; dylib_bytes.len()]).unwrap();
    let loaded = inspect_workload_package(&hyper, &package).await.unwrap();
    assert_eq!(loaded.binary_kind, BinaryKind::DynClib);
    assert!(matches!(
        loaded.manifest(),
        actr_pack::RuntimePackageManifest::V2(_)
    ));
    assert_eq!(fs::read(&cache_file).unwrap(), dylib_bytes);

    // A subsequent load may reuse the cache only while its bytes still match.
    inspect_workload_package(&hyper, &package).await.unwrap();
    assert_eq!(fs::read(&cache_file).unwrap(), dylib_bytes);
}
