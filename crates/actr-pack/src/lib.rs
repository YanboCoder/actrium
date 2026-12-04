//! actr-pack -- .actr package format
//!
//! Provides reading, writing, signing and verification of .actr ZIP STORE packages.
//!
//! ## Package structure
//!
//! ```text
//! {publisher}-{name}-{version}-{target}.actr
//! +-- manifest.toml       # manifest (TOML, signed payload)
//! +-- manifest.sig        # Ed25519 signature (64 bytes raw)
//! +-- manifest.lock.toml  # dependency lock (optional)
//! +-- bin/actr.wasm      # binary (STORE mode, uncompressed)
//! +-- proto/*.proto       # exported proto files (optional)
//! ```
//!
//! ## Signing chain
//!
//! ```text
//! binary bytes -> SHA-256 -> manifest.toml[binary.hash]
//!                                    |
//!                          manifest.toml bytes -> Ed25519 sign -> manifest.sig
//! ```

pub mod actr_package;
pub mod egress;
pub mod error;
pub mod identity;
pub mod load;
#[cfg(any(test, feature = "legacy-test-fixtures"))]
pub mod manifest;
pub mod oci;
#[cfg(any(test, feature = "legacy-test-fixtures"))]
pub mod pack;
pub mod realm;
pub mod registration;
#[cfg(all(feature = "profile-validation", not(target_arch = "wasm32")))]
pub mod release;
pub mod verify;

mod runtime;
mod util;

#[cfg(all(feature = "profile-validation", not(target_arch = "wasm32")))]
mod profiles;

pub use actr_package::{
    ACTR_PACKAGE_FORMAT_V2, ActrDependency, ActrDescriptor, ActrPackOptions, ActrPackageManifest,
    ActriumExtension, BROWSER_PROFILE_V1, HostRequirements, InspectedActrPackage,
    KEEL_GUEST_PROFILE_V1, KeelGuestDescriptor, PackageExtensions, PackageFileEntry,
    SignatureDescriptor, WorkloadDescriptor, inspect_actr_package, inspect_actr_package_bounded,
    pack_actr_package, read_actr_package_file, read_actr_workload, verify_actr_package,
};
pub use error::PackError;
pub use identity::{StorageNamespaceId, ValidatedActrIdentity};
#[cfg(any(test, feature = "legacy-test-fixtures"))]
pub use load::{
    load_binary, load_binary_bounded, read_glue_js, read_glue_js_bounded, read_lock_file,
    read_lock_file_bounded, read_manifest, read_proto_files, read_proto_files_bounded,
};
pub use load::{read_manifest_raw, read_signature};
#[cfg(any(test, feature = "legacy-test-fixtures"))]
pub use manifest::{
    BinaryEntry, BinaryKind, LockFileEntry, ManifestMetadata, PackageManifest, ProtoFileEntry,
    ResourceEntry,
};
#[cfg(any(test, feature = "legacy-test-fixtures"))]
pub use pack::{PackOptions, pack};
pub use registration::{MAX_REGISTRATION_MANIFEST_BYTES, RegistrationManifest};
pub use verify::{DEFAULT_MAX_VERIFIED_ENTRIES, DEFAULT_MAX_VERIFIED_ENTRY_BYTES, VerifiedPackage};
#[cfg(any(test, feature = "legacy-test-fixtures"))]
pub use verify::{PackageVerificationLimits, verify, verify_bounded, verify_with_limits};

#[cfg(not(target_arch = "wasm32"))]
pub use actr_package::{read_actr_package_file_manifest, verify_actr_package_file};
pub use runtime::{
    RuntimePackageManifest, VerifiedRuntimePackage, read_runtime_manifest,
    verify_runtime_package_bounded,
};

/// Compute deterministic key_id from Ed25519 public key bytes.
///
/// Algorithm: `"actr-pub-" + hex(sha256(public_key_bytes))[..16]`
///
/// This MUST match the server-side implementation in `loran-publisher-registry::crypto::compute_key_id`.
pub fn compute_key_id(public_key_bytes: &[u8]) -> String {
    let hex_str = util::sha256_hex(public_key_bytes);
    format!("actr-pub-{}", &hex_str[..16])
}
