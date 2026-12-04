//! `.actr` package verification + extraction — the browser-side equivalent of
//! [`actr_hyper::Hyper::attach`]'s prelude.
//!
//! Previously this logic was duplicated in JavaScript (`actr.sw.js`'s
//! `verifyActrPackage` + manual ZIP parsing). Now we delegate to the same
//! Rust code that the native host runs, compiled to WASM and exposed to JS
//! via `wasm-bindgen`.
//!
//! The module honours `actr-config::TrustAnchor` semantics:
//!   - `kind = "static"` — pre-configured Ed25519 pubkey (from `pubkey_b64`);
//!     used to verify the signed v2 manifest and inventory.
//!   - `kind = "registry"` — look up publisher keys over HTTP. **Not yet implemented
//!     on the browser side**; surfacing it produces a hard error instead of a
//!     silent skip (the native host has this via `RegistryTrust`; porting to
//!     the SW is a follow-up).
//!
//! Verification is **mandatory**. There is no "skip verify" path: a
//! misconfigured trust anchor errors out and the package never loads.

use actr_pack::{
    ActrPackageManifest, BROWSER_PROFILE_V1, HostRequirements, RuntimePackageManifest,
};
use base64::Engine as _;
use ed25519_dalek::VerifyingKey;
use semver::{Version, VersionReq};
use serde::Deserialize;
use wasm_bindgen::prelude::*;

use crate::dependency_aliases;

const HOST_PROFILE: &str = "actr.host/1";
const HOST_API_VERSION: Version = Version::new(1, 0, 0);
const DEPENDENCY_LOCK_PATH: &str = "manifest.lock.toml";

/// Trust anchor as received from the runtime config JSON. Matches
/// `actr_config::TrustAnchor`; we keep a local copy to avoid pulling
/// `actr-config` into the SW crate just for serde.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TrustAnchorCfg {
    Static {
        #[serde(default)]
        pubkey_b64: Option<String>,
        #[serde(default)]
        #[allow(dead_code)] // browser has no FS; pubkey_file is resolved host-side
        pubkey_file: Option<String>,
    },
    Registry {
        #[allow(dead_code)] // carried for error messaging only
        endpoint: String,
    },
}

/// Output of [`verify_and_extract_actr_package`].
///
/// Kept as an opaque handle exposed to JS via getters. Avoids round-tripping
/// binary bytes through JSON.
#[wasm_bindgen]
pub struct ExtractedPackage {
    manifest_json: String,
    binary: Vec<u8>,
    glue_js: Option<String>,
    lock_file_toml: Option<String>,
}

#[wasm_bindgen]
impl ExtractedPackage {
    /// Verified package manifest, serialized as JSON. Fields mirror
    /// the signed Actr identity.
    #[wasm_bindgen(getter)]
    pub fn manifest_json(&self) -> String {
        self.manifest_json.clone()
    }

    /// Verified binary bytes (WASM module) extracted from the `.actr` ZIP.
    #[wasm_bindgen(getter)]
    pub fn binary(&self) -> Vec<u8> {
        self.binary.clone()
    }

    /// wasm-bindgen JS glue text extracted from `resources/glue.js`, if any.
    /// Returns `None` when the package carries no glue (guest-bridge mode or
    /// pure-Rust packages).
    #[wasm_bindgen(getter)]
    pub fn glue_js(&self) -> Option<String> {
        self.glue_js.clone()
    }

    /// Verified dependency lock contents, when the package declares one.
    #[wasm_bindgen(getter)]
    pub fn lock_file_toml(&self) -> Option<String> {
        self.lock_file_toml.clone()
    }
}

/// Verify a `.actr` package against the provided trust anchors and return
/// its extracted parts.
///
/// Browser-side equivalent of the `Hyper::verify_package` → `load_binary`
/// step on native. Always runs the full signature + binary hash chain;
/// there is no "skip verify" escape hatch.
///
/// # Parameters
/// - `package_bytes` — the raw `.actr` ZIP bytes
/// - `trust_anchors_json` — JSON array of `TrustAnchor` entries
///   (shape matches `actr_config::TrustAnchor`). The SW tries every usable
///   `kind = "static"` entry; registry-only trust causes a hard error until
///   the SW learns to do async Issuer key lookup.
///
/// # Errors
/// Raises a `JsError` with a descriptive message on:
/// - malformed trust config
/// - no usable static anchor (empty, missing `pubkey_b64`, or only `registry`)
/// - invalid / wrong-size public key
/// - signature mismatch, tampered binary, missing manifest, etc.
#[wasm_bindgen]
pub fn verify_and_extract_actr_package(
    package_bytes: &[u8],
    trust_anchors_json: &str,
) -> Result<ExtractedPackage, JsError> {
    let anchors: Vec<TrustAnchorCfg> = serde_json::from_str(trust_anchors_json)
        .map_err(|e| JsError::new(&format!("trust config is not valid JSON: {e}")))?;

    let static_keys = resolve_static_pubkeys(&anchors);
    if static_keys.is_empty() {
        return Err(JsError::new(
            "no usable static trust anchor in config: browser runtime requires a `kind=\"static\"` entry with `pubkey_b64`; registry-only trust is not supported in the browser",
        ));
    }

    let mut verification_errors = Vec::new();
    let mut verified = None;
    for pubkey_b64 in static_keys {
        let vk = match parse_pubkey(&pubkey_b64) {
            Ok(vk) => vk,
            Err(error) => {
                verification_errors.push(format!("{error:?}"));
                continue;
            }
        };
        match actr_pack::verify_runtime_package_bounded(
            package_bytes,
            &vk,
            actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
        ) {
            Ok(package) => {
                verified = Some(package);
                break;
            }
            Err(error) => verification_errors.push(error.to_string()),
        }
    }
    let verified = verified.ok_or_else(|| {
        JsError::new(&format!(
            "package verification failed for every static trust anchor: {}",
            verification_errors.join("; ")
        ))
    })?;

    let RuntimePackageManifest::V2(manifest) = verified.manifest;
    if manifest.workload.profile != BROWSER_PROFILE_V1 {
        return Err(JsError::new("browser runtime requires actr.browser/1"));
    }
    check_browser_host(&manifest.host)?;

    let read_text = |path: &str, role: &str| {
        if !manifest
            .files
            .iter()
            .any(|file| file.path == path && file.role == role)
        {
            return Ok(None);
        }
        let bytes = manifest
            .read_declared_file(
                package_bytes,
                path,
                actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
            )
            .map_err(|e| JsError::new(&format!("extract {path}: {e}")))?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| JsError::new(&format!("invalid UTF-8 in {path}: {e}")))
    };
    if manifest
        .files
        .iter()
        .any(|file| (file.path == DEPENDENCY_LOCK_PATH) != (file.role == "lock"))
    {
        return Err(JsError::new(
            "dependency lock must be manifest.lock.toml with role `lock`",
        ));
    }
    let lock_file_toml = read_text(DEPENDENCY_LOCK_PATH, "lock")?;
    dependency_aliases::validate_declarations(lock_file_toml.as_deref(), &manifest.dependencies)
        .map_err(|error| JsError::new(&error))?;

    let binary = manifest
        .read_declared_file(
            package_bytes,
            &manifest.workload.entry,
            actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
        )
        .map_err(|e| JsError::new(&format!("extract binary: {e}")))?;
    if !binary.starts_with(b"\0asm\x01\x00\x00\x00") {
        return Err(JsError::new(
            "actr.browser/1 requires a core WebAssembly module",
        ));
    }
    let glue_js = read_text("resources/glue.js", "resource")?;

    Ok(ExtractedPackage {
        manifest_json: manifest_to_json(&manifest)?,
        binary,
        glue_js,
        lock_file_toml,
    })
}

fn check_browser_host(host: &HostRequirements) -> Result<(), JsError> {
    if host.profile != HOST_PROFILE {
        return Err(JsError::new(&format!(
            "browser runtime does not support host.profile `{}`",
            host.profile
        )));
    }
    let api = VersionReq::parse(&host.api)
        .map_err(|error| JsError::new(&format!("invalid host.api: {error}")))?;
    if !api.matches(&HOST_API_VERSION) {
        return Err(JsError::new(&format!(
            "browser Host API {HOST_API_VERSION} does not satisfy {api}"
        )));
    }
    // The browser guest bridge exposes a fixed API without capability negotiation.
    if !host.required_capabilities.is_empty() {
        return Err(JsError::new(&format!(
            "browser Host does not grant required capabilities: {}",
            host.required_capabilities.join(", ")
        )));
    }
    Ok(())
}

fn resolve_static_pubkeys(anchors: &[TrustAnchorCfg]) -> Vec<String> {
    anchors
        .iter()
        .filter_map(|anchor| match anchor {
            TrustAnchorCfg::Static {
                pubkey_b64: Some(b64),
                ..
            } if !b64.is_empty() && b64 != "__PUBLISHER_PUBKEY_PLACEHOLDER__" => Some(b64.clone()),
            _ => None,
        })
        .collect()
}

fn parse_pubkey(b64: &str) -> Result<VerifyingKey, JsError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| JsError::new(&format!("invalid base64 pubkey: {e}")))?;
    let arr: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
        JsError::new(&format!(
            "pubkey must be exactly 32 bytes, got {}",
            bytes.len()
        ))
    })?;
    VerifyingKey::from_bytes(&arr)
        .map_err(|e| JsError::new(&format!("invalid Ed25519 pubkey: {e}")))
}

fn manifest_to_json(manifest: &ActrPackageManifest) -> Result<String, JsError> {
    serde_json::to_string(&manifest.actr)
        .map_err(|e| JsError::new(&format!("serialize manifest: {e}")))
}
