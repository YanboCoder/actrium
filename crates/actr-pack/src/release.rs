//! Workload validation for the staged files of a Publisher signing request.

use std::{fs::File, io::Read, path::Path};

use crate::{
    ActrPackageManifest, DEFAULT_MAX_VERIFIED_ENTRY_BYTES, PackError, egress,
    oci::{CONTAINER_PROFILE, validate_package_image},
};

/// Validate private, staged payloads after checking their sizes and digests
/// against the exact manifest submitted for signing.
pub fn validate_signing_payloads(
    manifest: &ActrPackageManifest,
    directory: &Path,
    unpacked_layer_bytes: u64,
) -> Result<(), PackError> {
    let read = |path: &str| {
        let entry = manifest
            .files
            .iter()
            .find(|entry| entry.path == path)
            .ok_or_else(|| {
                PackError::InvalidPackage(format!("file `{path}` is not declared by the manifest"))
            })?;
        if entry.size > DEFAULT_MAX_VERIFIED_ENTRY_BYTES as u64 {
            return Err(PackError::InvalidPackage(format!(
                "file `{path}` exceeds the workload metadata limit"
            )));
        }
        let mut bytes = Vec::new();
        File::open(directory.join(&entry.path))?
            .take(entry.size.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 != entry.size {
            return Err(PackError::InvalidPackage(format!(
                "file size mismatch for `{path}`"
            )));
        }
        Ok(bytes)
    };
    if manifest.workload.profile == CONTAINER_PROFILE {
        validate_package_image(manifest, directory, unpacked_layer_bytes)?;
    } else {
        manifest.validate_workload_payload_with(read)?;
    }
    egress::validate_privacy_contract(manifest, read)?;
    Ok(())
}
