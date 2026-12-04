#![cfg(target_arch = "wasm32")]

use actr_pack::{
    ActrDependency, ActrPackOptions, ActrPackageManifest, BROWSER_PROFILE_V1, PackageFileEntry,
};
use actr_sw_host::install_dependency_lock;
use actr_sw_host::package::{ExtractedPackage, verify_and_extract_actr_package};
use base64::Engine as _;
use ed25519_dalek::SigningKey;
use wasm_bindgen::JsValue;

const DEPENDENCY_LOCK_PATH: &str = "manifest.lock.toml";
const WASM_MODULE: &[u8] = b"\0asm\x01\x00\x00\x00";
const LOCK: &str = r#"
[metadata]
version = 2
generated_at = "2026-08-06T00:00:00Z"

[[dependency]]
name = "Echo"
alias = "echo"
actr_type = "acme.example/Echo@1.2.3"
fingerprint = "service_semantic:echo"
cached_at = "2026-08-06T00:00:00Z"

[[dependency.files]]
path = "echo.proto"
fingerprint = "semantic:echo"
"#;

fn browser_manifest() -> ActrPackageManifest {
    let mut manifest = ActrPackageManifest::from_toml(include_str!(
        "../../../../../crates/actr-pack/tests/fixtures/registration-v2.toml"
    ))
    .unwrap();
    manifest.workload.profile = BROWSER_PROFILE_V1.into();
    manifest
}

fn verify_signed(
    mut manifest: ActrPackageManifest,
    lock: Option<&str>,
) -> Result<ExtractedPackage, String> {
    let mut payloads =
        std::collections::BTreeMap::from([(manifest.workload.entry.clone(), WASM_MODULE.to_vec())]);
    if let Some(lock) = lock {
        manifest.files.push(PackageFileEntry {
            path: DEPENDENCY_LOCK_PATH.into(),
            role: "lock".into(),
            media_type: "application/toml".into(),
            size: lock.len() as u64,
            sha256: "0".repeat(64),
        });
        payloads.insert(DEPENDENCY_LOCK_PATH.into(), lock.as_bytes().to_vec());
    }
    let key = SigningKey::from_bytes(&[7; 32]);
    let trust = serde_json::json!([{
        "kind": "static",
        "pubkey_b64": base64::engine::general_purpose::STANDARD
            .encode(key.verifying_key().to_bytes()),
    }]);
    let package = actr_pack::pack_actr_package(&ActrPackOptions {
        manifest,
        payloads,
        signing_key: key,
    })
    .unwrap();
    verify_and_extract_actr_package(&package, &trust.to_string())
        .map_err(|error| js_sys::Error::from(JsValue::from(error)).message().into())
}

#[wasm_bindgen_test::wasm_bindgen_test]
fn browser_package_enforces_signed_host_requirements() {
    let manifest = browser_manifest();
    assert!(verify_signed(manifest.clone(), None).is_ok());

    let mut incompatible = manifest.clone();
    incompatible.host.profile = "actr.host/2".into();
    let error = verify_signed(incompatible, None).err().unwrap();
    assert!(error.contains("host.profile"), "{error}");

    for api in ["^2.0.0", "invalid"] {
        let mut incompatible = manifest.clone();
        incompatible.host.api = api.into();
        let error = verify_signed(incompatible, None).err().unwrap();
        assert!(
            error.contains("API") || error.contains("host.api"),
            "{error}"
        );
    }

    let mut incompatible = manifest;
    incompatible
        .host
        .required_capabilities
        .push("ui.render".into());
    let error = verify_signed(incompatible, None).err().unwrap();
    assert!(error.contains("ui.render"), "{error}");
}

#[wasm_bindgen_test::wasm_bindgen_test]
fn browser_package_checks_signed_lock_against_declarations() {
    let mut manifest = browser_manifest();
    manifest.dependencies.insert(
        "echo".into(),
        ActrDependency {
            actr: "acme.example/Echo".into(),
            version: "^1.0.0".into(),
            contract: None,
            required: true,
        },
    );
    let verified = verify_signed(manifest.clone(), Some(LOCK)).unwrap();
    assert_eq!(verified.lock_file_toml().as_deref(), Some(LOCK));
    install_dependency_lock(verified.lock_file_toml()).unwrap();
    install_dependency_lock(None).unwrap();

    for (locked, expected) in [
        (
            LOCK.replace("acme.example/Echo", "acme.example/Other"),
            "does not satisfy",
        ),
        (LOCK.replace("@1.2.3", "@2.0.0"), "does not satisfy"),
        (
            LOCK.replace("alias = \"echo\"", "alias = \"extra\""),
            "undeclared dependency alias",
        ),
    ] {
        let error = verify_signed(manifest.clone(), Some(&locked))
            .err()
            .unwrap();
        assert!(error.contains(expected), "{error}");
    }

    let error = verify_signed(manifest.clone(), None).err().unwrap();
    assert!(
        error.contains("required dependency `echo` is missing"),
        "{error}"
    );
    manifest.dependencies.get_mut("echo").unwrap().required = false;
    assert!(verify_signed(manifest, None).is_ok());
}
