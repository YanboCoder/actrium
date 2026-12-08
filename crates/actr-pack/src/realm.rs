//! Verify the Service and Front chosen by a signed App Profile.
mod dependencies;
pub use dependencies::{
    check_realm_dependencies, check_realm_dependencies_to, check_realm_package_dependencies,
};

use actr_protocol::app_profile::AppProfilePackage;
use actr_protocol::{ActrType, PackageSigningKey};
use semver::{Version, VersionReq};
#[cfg(not(target_arch = "wasm32"))]
use std::{
    fs::File,
    io::{Read, Seek},
    path::Path,
};

use crate::actr_package::{
    ActrPackageManifest, InspectedActrPackage, KEEL_GUEST_PROFILE_V1, inspect_actr_package_bounded,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::{
    DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
    actr_package::inspect_actr_package_archive,
    oci::{OciArchive, OciLimits, VerifiedOciPackage, hash_and_copy, open_zip},
};
use crate::{PackError, PackageFileEntry, oci::CONTAINER_PROFILE, util::sha256_hex};

/// `keys` must come from the accepted Publisher Profile for `reference.type`.
pub fn verify_realm_archive(
    reference: &AppProfilePackage,
    bytes: &[u8],
    keys: &[PackageSigningKey],
    limit: usize,
) -> Result<InspectedActrPackage, PackError> {
    if bytes.len() > limit {
        return Err(PackError::InvalidPackage(format!(
            "{} is too large. The limit is {limit} bytes.",
            reference.r#type
        )));
    }
    if reference
        .fixed_digest()
        .is_some_and(|digest| sha256_hex(bytes) != digest)
    {
        return Err(PackError::InvalidPackage(format!(
            "{} does not match the selected SHA-256.",
            reference.r#type
        )));
    }
    let verified = inspect_actr_package_bounded(bytes, limit, limit)?;
    verify_realm_signature(reference, &verified, keys)?;
    verified.manifest.read_privacy_contract(bytes, limit)?;
    verify_archive_actr(reference, &verified.manifest)?;
    Ok(verified)
}

/// A verified non-container Realm archive backed by a private snapshot.
#[cfg(not(target_arch = "wasm32"))]
pub struct VerifiedRealmArchive {
    file: File,
    pub manifest: ActrPackageManifest,
}

#[cfg(not(target_arch = "wasm32"))]
impl VerifiedRealmArchive {
    pub fn read_metadata(&self, path: &str) -> Result<Vec<u8>, PackError> {
        self.manifest
            .read_declared_file_from(&self.file, path, DEFAULT_MAX_VERIFIED_ENTRY_BYTES)
    }

    pub fn privacy_contract(
        &self,
    ) -> Result<Option<crate::egress::PackagePrivacyContract>, PackError> {
        self.manifest
            .read_privacy_contract_with(|path| self.read_metadata(path))
    }
}

/// Verify a non-container Realm archive without buffering it in memory.
#[cfg(not(target_arch = "wasm32"))]
pub fn verify_realm_archive_file(
    reference: &AppProfilePackage,
    source: impl Read,
    keys: &[PackageSigningKey],
    limit: usize,
    staging_parent: &Path,
) -> Result<VerifiedRealmArchive, PackError> {
    let mut file = tempfile::tempfile_in(staging_parent)?;
    let (digest, _) = hash_and_copy(source, &mut file, limit as u64)?;
    let digest = hex::encode(digest);
    if reference
        .fixed_digest()
        .is_some_and(|expected| expected != digest)
    {
        return Err(PackError::InvalidPackage(format!(
            "{} does not match the selected SHA-256.",
            reference.r#type
        )));
    }
    file.rewind()?;
    let verified = inspect_actr_package_archive(&mut open_zip(&file)?, limit, limit)?;
    verify_realm_signature(reference, &verified, keys)?;
    verify_archive_actr(reference, &verified.manifest)?;
    Ok(VerifiedRealmArchive {
        file,
        manifest: verified.manifest,
    })
}

fn verify_realm_signature(
    reference: &AppProfilePackage,
    verified: &InspectedActrPackage,
    keys: &[PackageSigningKey],
) -> Result<(), PackError> {
    let key = trusted_key(reference, &verified.manifest, keys)?;
    verified.verify_signature(&key).map_err(|_| {
        PackError::SignatureVerificationFailed(format!(
            "The signature for {} is invalid.",
            reference.r#type
        ))
    })
}

/// Verify a downloadable OCI package from a bounded disk snapshot.
#[cfg(not(target_arch = "wasm32"))]
pub fn verify_realm_oci_archive(
    reference: &AppProfilePackage,
    source: impl std::io::Read,
    keys: &[PackageSigningKey],
    limits: OciLimits,
    staging_parent: &std::path::Path,
) -> Result<VerifiedOciPackage, PackError> {
    let archive = OciArchive::snapshot_in(source, limits, staging_parent)?;
    let digest = hex::encode(archive.archive_digest());
    if reference.fixed_digest() != Some(digest.as_str()) {
        return Err(PackError::InvalidPackage(format!(
            "{} does not match the selected SHA-256.",
            reference.r#type
        )));
    }
    let manifest = &archive.metadata().manifest;
    verify_archive_actr(reference, manifest)?;
    let key = trusted_key(reference, manifest, keys)?;
    archive.verify(&key, Some(staging_parent))
}

fn trusted_key(
    reference: &AppProfilePackage,
    manifest: &ActrPackageManifest,
    keys: &[PackageSigningKey],
) -> Result<ed25519_dalek::VerifyingKey, PackError> {
    let untrusted_key = || {
        PackError::SignatureVerificationFailed(format!(
            "The publisher does not trust the signing key for {}.",
            reference.r#type
        ))
    };
    keys.iter()
        .find(|key| {
            key.id == manifest.signature.key_id
                && reference
                    .local_path
                    .as_ref()
                    .is_none_or(|local| local.matches_signing_key(key))
        })
        .ok_or_else(untrusted_key)?
        .verification_key()
        .map_err(|_| untrusted_key())
}

fn verify_archive_actr(
    reference: &AppProfilePackage,
    manifest: &ActrPackageManifest,
) -> Result<(), PackError> {
    let actual = manifest.actr_type();
    if actual != reference.r#type {
        return Err(PackError::InvalidPackage(format!(
            "You selected {}, but the archive contains {actual}.",
            reference.r#type
        )));
    }
    Ok(())
}

/// Check the signed manifests after both archives have passed `verify_realm_archive`.
/// Platform capabilities and permission grants are still enforced by the loading Host.
pub fn check_realm_pair(
    service: &ActrPackageManifest,
    front: &ActrPackageManifest,
) -> Result<(), PackError> {
    let invalid = |reason: &str| PackError::InvalidPackage(reason.into());
    if !matches!(
        service.workload.profile.as_str(),
        "actr.component/1" | "actr.native/1" | "actr.linked/1" | CONTAINER_PROFILE
    ) {
        return Err(invalid("unsupported Realm Service workload profile"));
    }
    let service_type = ActrType::from_string_repr(&service.actr_type())
        .map_err(|error| PackError::InvalidPackage(error.to_string()))?;
    let front_contract = check_front_service_dependency(front, &service_type)?;
    let matches_export = matches_rpc_export(service, front_contract, || {
        invalid("Service has no exported RPC Proto")
    })?;
    if !matches_export {
        return Err(invalid(&format!(
            "The RPC definitions in {} and {} do not match.",
            front.actr_type(),
            service.actr_type()
        )));
    }
    Ok(())
}

/// Match a signed dependency contract against the target's profile-specific export.
fn matches_rpc_export(
    target: &ActrPackageManifest,
    contract: &PackageFileEntry,
    missing_export: impl FnOnce() -> PackError,
) -> Result<bool, PackError> {
    let matches = match target.workload.profile.as_str() {
        "actr.component/1" | CONTAINER_PROFILE => {
            let export = target.rpc_contract()?.ok_or_else(missing_export)?;
            target
                .files
                .iter()
                .any(|file| file.path == export && file.sha256 == contract.sha256)
        }
        _ => target
            .local_rpc_contracts()
            .any(|file| file.sha256 == contract.sha256),
    };
    Ok(matches)
}

/// Check the verified Front against the exact Service type selected by its Realm.
pub fn check_front_service_dependency<'a>(
    front: &'a ActrPackageManifest,
    service: &ActrType,
) -> Result<&'a crate::PackageFileEntry, PackError> {
    let invalid = |reason: &str| PackError::InvalidPackage(reason.into());
    if front.workload.profile != KEEL_GUEST_PROFILE_V1 {
        return Err(invalid("unsupported Realm Front workload profile"));
    }
    let dep = front
        .dependencies
        .get("service")
        .filter(|d| d.required)
        .ok_or_else(|| invalid("Front must declare a required service dependency"))?;
    let expected = format!("{}/{}", service.publisher, service.name);
    let constraint = VersionReq::parse(&dep.version)
        .map_err(|_| invalid("invalid Front Service version requirement"))?;
    let version =
        Version::parse(&service.version).map_err(|_| invalid("invalid Service version"))?;
    if dep.actr != expected || !constraint.matches(&version) {
        return Err(invalid(&format!(
            "{} needs {} {}, but {} is selected.",
            front.actr_type(),
            dep.actr,
            dep.version,
            service.to_string_repr()
        )));
    }
    let front_path = dep
        .contract
        .as_deref()
        .filter(|p| p.ends_with(".proto"))
        .ok_or_else(|| invalid("Front service dependency needs an RPC Proto contract"))?;
    front
        .files
        .iter()
        .find(|file| file.role == "contract" && file.path == front_path)
        .ok_or_else(|| invalid("Front does not declare its service dependency's RPC Proto"))
}

/// Authenticate the optional contract carried by an already verified Service archive.
/// This returns evidence for policy evaluation; it does not grant any capability.
pub fn privacy_contract_digest(
    manifest: &ActrPackageManifest,
    archive: &[u8],
    limit: usize,
) -> Result<Option<String>, PackError> {
    Ok(manifest
        .read_privacy_contract(archive, limit)?
        .map(|contract| contract.sha256))
}
