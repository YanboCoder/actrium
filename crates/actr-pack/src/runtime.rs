//! Versioned package manifests and full verification for native runtimes.

use actr_protocol::ActrType;
use ed25519_dalek::VerifyingKey;

use crate::{
    ActrPackageManifest, PackError, ValidatedActrIdentity, VerifiedPackage,
    actr_package::verify_actr_package_bounded, read_manifest_raw,
};

/// The authenticated Actr Package manifest understood by the runtime.
#[derive(Debug, Clone)]
pub enum RuntimePackageManifest {
    V2(Box<ActrPackageManifest>),
}

impl RuntimePackageManifest {
    pub fn actr_type(&self) -> ActrType {
        let Self::V2(manifest) = self;
        ActrType {
            publisher: manifest.actr.publisher.clone(),
            name: manifest.actr.name.clone(),
            version: manifest.actr.version.clone(),
        }
    }

    pub fn signing_key_id(&self) -> Option<&str> {
        let Self::V2(manifest) = self;
        Some(&manifest.signature.key_id)
    }
}

pub type VerifiedRuntimePackage = VerifiedPackage<RuntimePackageManifest>;

/// Read a bounded, unverified actr-package/2 manifest.
pub fn read_runtime_manifest(bytes: &[u8]) -> Result<RuntimePackageManifest, PackError> {
    parse_runtime_manifest(&read_manifest_raw(bytes)?)
}

pub(crate) fn parse_runtime_manifest(source: &str) -> Result<RuntimePackageManifest, PackError> {
    ActrPackageManifest::from_toml(source)
        .map(|manifest| RuntimePackageManifest::V2(Box::new(manifest)))
}

/// Authenticate the signed manifest and verify its declared payloads.
pub fn verify_runtime_package_bounded(
    bytes: &[u8],
    key: &VerifyingKey,
    max_payload_bytes: usize,
) -> Result<VerifiedRuntimePackage, PackError> {
    let verified = verify_actr_package_bounded(bytes, key, max_payload_bytes)?;
    let manifest = RuntimePackageManifest::V2(Box::new(verified.manifest));
    ValidatedActrIdentity::from_actr_type(manifest.actr_type())
        .map_err(|error| PackError::InvalidPackage(error.to_string()))?;
    Ok(VerifiedRuntimePackage {
        manifest,
        manifest_raw: verified.manifest_raw,
        sig_raw: verified.signature_raw,
        signing_public_key: key.to_bytes(),
    })
}
