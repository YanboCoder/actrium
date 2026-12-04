//! Versioned Actr Package (`actr-package/2`) support.
//!
//! This module implements the profile-neutral package shape documented in
//! `actr/protocols/actr-package.zh.md`.  The older flat binary manifest stays
//! fixture code is available only to tests of legacy-package rejection.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Seek, Write};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

use crate::egress::PackagePrivacyContract;
use crate::error::PackError;
use crate::oci::{CONTAINER_PROFILE, OciWorkloadDescriptor, validate_oci_manifest};
use crate::util::{read_zip_entry_bounded, sha256_hex, sha256_zip_entry_bounded};
use crate::verify::{DEFAULT_MAX_VERIFIED_ENTRIES, DEFAULT_MAX_VERIFIED_ENTRY_BYTES};

pub const ACTR_PACKAGE_FORMAT_V2: &str = "actr-package/2";
/// Superseded format identifier; rejected with a migration hint.
const ACTR_PACKAGE_FORMAT_V1: &str = "actr-package/1";
pub const BROWSER_PROFILE_V1: &str = "actr.browser/1";
pub const KEEL_GUEST_PROFILE_V1: &str = "keel.guest/1";
/// Component capability for a read-only WASI data directory.
pub const WASI_DATA_READ_ONLY: &str = "wasi.data.read-only";
/// Component capability for a read-write WASI data directory.
pub const WASI_DATA_READ_WRITE: &str = "wasi.data.read-write";
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_SIGNATURE_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActrPackageManifest {
    pub format: String,
    pub actr: ActrDescriptor,
    pub workload: WorkloadDescriptor,
    pub host: HostRequirements,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<String, ActrDependency>,
    #[serde(default, skip_serializing_if = "PackageExtensions::is_empty")]
    pub extensions: PackageExtensions,
    pub signature: SignatureDescriptor,
    #[serde(default)]
    pub files: Vec<PackageFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActrDescriptor {
    pub publisher: String,
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadDescriptor {
    pub profile: String,
    pub entry: String,
    #[serde(
        default,
        rename = "rpc-contract",
        skip_serializing_if = "Option::is_none"
    )]
    pub rpc_contract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keel: Option<KeelGuestDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oci: Option<OciWorkloadDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeelGuestDescriptor {
    pub runtime: String,
    #[serde(rename = "guest-api")]
    pub guest_api: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostRequirements {
    pub profile: String,
    pub api: String,
    #[serde(default, rename = "required-capabilities")]
    pub required_capabilities: Vec<String>,
    #[serde(default, rename = "optional-capabilities")]
    pub optional_capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActrDependency {
    pub actr: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
    #[serde(default = "default_true")]
    pub required: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageExtensions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actrium: Option<ActriumExtension>,
}

impl PackageExtensions {
    fn is_empty(&self) -> bool {
        self.actrium.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActriumExtension {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(
        default,
        rename = "theme-color",
        skip_serializing_if = "Option::is_none"
    )]
    pub theme_color: Option<String>,
    #[serde(default, rename = "left-panel-default-visible")]
    pub left_panel_default_visible: bool,
    #[serde(default, rename = "right-panel-default-visible")]
    pub right_panel_default_visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignatureDescriptor {
    pub algorithm: String,
    #[serde(rename = "key-id")]
    pub key_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageFileEntry {
    pub path: String,
    pub role: String,
    #[serde(rename = "media-type")]
    pub media_type: String,
    pub size: u64,
    pub sha256: String,
}

/// Rejects `actr-package/1` manifests, which named the publisher field
/// differently, with an actionable error instead of a generic parse failure.
fn reject_legacy_manifest(source: &str) -> Result<(), PackError> {
    let Ok(value) = source.parse::<toml::Table>() else {
        return Ok(());
    };
    let legacy_key = value
        .get("actr")
        .and_then(toml::Value::as_table)
        .is_some_and(|actr| actr.contains_key(LEGACY_PUBLISHER_KEY));
    let legacy_format =
        value.get("format").and_then(toml::Value::as_str) == Some(ACTR_PACKAGE_FORMAT_V1);
    if legacy_key || legacy_format {
        return Err(PackError::InvalidPackage(format!(
            "{ACTR_PACKAGE_FORMAT_V1} manifests are no longer supported: set `format = \"{ACTR_PACKAGE_FORMAT_V2}\"` and replace the old identity section with `[actr]` and use `actr.publisher`"
        )));
    }
    Ok(())
}

const LEGACY_PUBLISHER_KEY: &str = "manufacturer";

impl ActrPackageManifest {
    /// Check the supported Workload Profile of an already verified package.
    #[cfg(all(feature = "profile-validation", not(target_arch = "wasm32")))]
    pub fn validate_workload_payload(&self, bytes: &[u8]) -> Result<(), PackError> {
        self.validate_workload_payload_with(|path| {
            self.read_declared_file(bytes, path, DEFAULT_MAX_VERIFIED_ENTRY_BYTES)
        })
    }

    /// Validate the supported profile using entries from the verified archive.
    #[cfg(all(feature = "profile-validation", not(target_arch = "wasm32")))]
    pub fn validate_workload_payload_with(
        &self,
        read: impl Fn(&str) -> Result<Vec<u8>, PackError>,
    ) -> Result<(), PackError> {
        crate::profiles::validate_workload(self, read)
    }

    pub fn from_toml(source: &str) -> Result<Self, PackError> {
        reject_legacy_manifest(source)?;
        let manifest: Self = toml::from_str(source)
            .map_err(|error| PackError::ManifestParseError(error.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn to_toml(&self) -> Result<String, PackError> {
        self.validate()?;
        toml::to_string_pretty(self)
            .map_err(|error| PackError::ManifestParseError(error.to_string()))
    }

    pub fn actr_type(&self) -> String {
        format!(
            "{}/{}@{}",
            self.actr.publisher, self.actr.name, self.actr.version
        )
    }

    pub fn workload_file(&self) -> Result<&PackageFileEntry, PackError> {
        self.files
            .iter()
            .find(|file| file.path == self.workload.entry)
            .ok_or_else(|| {
                PackError::InvalidPackage(format!(
                    "workload entry `{}` is not declared in files",
                    self.workload.entry
                ))
            })
    }

    /// Select the signed RPC Proto for a single-contract workload profile.
    pub fn rpc_contract(&self) -> Result<Option<&str>, PackError> {
        if self.workload.profile != CONTAINER_PROFILE {
            return self.component_rpc_contract();
        }
        let Some(path) = self.workload.rpc_contract.as_deref() else {
            return Ok(None);
        };
        if self.local_rpc_contracts().any(|file| file.path == path) {
            Ok(Some(path))
        } else {
            Err(PackError::InvalidPackage(format!(
                "workload.rpc-contract `{path}` must name a declared local Proto contract"
            )))
        }
    }

    /// Select the signed RPC Proto exported by a native Component.
    pub fn component_rpc_contract(&self) -> Result<Option<&str>, PackError> {
        let explicit = self.workload.rpc_contract.as_deref();
        if self.workload.profile != "actr.component/1" {
            return if explicit.is_some() {
                Err(PackError::InvalidPackage(
                    "workload.rpc-contract requires the actr.component/1 profile".into(),
                ))
            } else {
                Ok(None)
            };
        }
        if let Some(path) = explicit {
            return if path.ends_with(".proto")
                && self
                    .files
                    .iter()
                    .any(|file| file.role == "contract" && file.path == path)
            {
                Ok(Some(path))
            } else {
                Err(PackError::InvalidPackage(format!(
                    "workload.rpc-contract `{path}` must name a declared .proto with role `contract`"
                )))
            };
        }
        let mut local = self.local_rpc_contracts();
        let contract = local.next().map(|file| file.path.as_str());
        if local.next().is_some() {
            return Err(PackError::InvalidPackage(
                "multiple RPC Proto exports; set workload.rpc-contract to select one".into(),
            ));
        }
        Ok(contract)
    }

    /// Infer local RPC Proto exports from the declared file table.
    ///
    /// Includes `.proto` files with role `contract`, excluding every path used
    /// by a dependency's `contract`. This profile-neutral iterator preserves
    /// `files` order and does not apply the Component-only `workload.rpc-contract`
    /// selector; use [`Self::component_rpc_contract`] for Component selection.
    /// Authenticate the manifest first, then read entries from the same verified
    /// archive with [`Self::read_declared_file`].
    pub fn local_rpc_contracts(&self) -> impl Iterator<Item = &PackageFileEntry> {
        self.files.iter().filter(|file| {
            file.role == "contract"
                && file.path.ends_with(".proto")
                && !self
                    .dependencies
                    .values()
                    .any(|dep| dep.contract.as_deref() == Some(file.path.as_str()))
        })
    }

    /// Read a declared entry from the same archive bytes that were verified.
    pub fn read_declared_file(
        &self,
        bytes: &[u8],
        path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, PackError> {
        self.read_declared_file_from(Cursor::new(bytes), path, max_bytes)
    }

    /// Read a declared entry from the same seekable archive that was verified.
    pub fn read_declared_file_from(
        &self,
        source: impl Read + Seek,
        path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, PackError> {
        if !self.files.iter().any(|file| file.path == path) {
            return Err(PackError::InvalidPackage(format!(
                "file `{path}` is not declared by the verified manifest"
            )));
        }
        let mut archive = zip::ZipArchive::new(source)?;
        read_zip_entry_bounded(&mut archive, path, max_bytes)
    }

    /// Read the signed contract and validate its local egress declarations.
    /// The manifest and archive must already have passed package authentication.
    pub fn read_privacy_contract(
        &self,
        bytes: &[u8],
        max_bytes: usize,
    ) -> Result<Option<PackagePrivacyContract>, PackError> {
        self.read_privacy_contract_with(|path| self.read_declared_file(bytes, path, max_bytes))
    }

    pub(crate) fn read_privacy_contract_with(
        &self,
        read: impl Fn(&str) -> Result<Vec<u8>, PackError>,
    ) -> Result<Option<PackagePrivacyContract>, PackError> {
        crate::egress::validate_privacy_contract(self, read)
    }

    pub fn validate(&self) -> Result<(), PackError> {
        if self.format != ACTR_PACKAGE_FORMAT_V2 {
            return Err(PackError::InvalidPackage(format!(
                "unsupported package format `{}`",
                self.format
            )));
        }
        for (field, value) in [
            ("actr.publisher", self.actr.publisher.as_str()),
            ("actr.name", self.actr.name.as_str()),
            ("actr.version", self.actr.version.as_str()),
            ("workload.profile", self.workload.profile.as_str()),
            ("workload.entry", self.workload.entry.as_str()),
            ("host.profile", self.host.profile.as_str()),
            ("host.api", self.host.api.as_str()),
            ("signature.key-id", self.signature.key_id.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(PackError::InvalidPackage(format!(
                    "{field} must not be empty"
                )));
            }
        }
        if self.signature.algorithm != "ed25519" {
            return Err(PackError::InvalidPackage(
                "signature.algorithm must be `ed25519`".to_string(),
            ));
        }
        validate_package_path(&self.workload.entry)?;
        if self.workload.profile == KEEL_GUEST_PROFILE_V1 {
            let keel = self.workload.keel.as_ref().ok_or_else(|| {
                PackError::InvalidPackage("keel.guest/1 requires [workload.keel]".to_string())
            })?;
            if keel.guest_api != KEEL_GUEST_PROFILE_V1 {
                return Err(PackError::InvalidPackage(format!(
                    "workload.keel.guest-api must be `{KEEL_GUEST_PROFILE_V1}`"
                )));
            }
            if keel.runtime.trim().is_empty() {
                return Err(PackError::InvalidPackage(
                    "workload.keel.runtime must not be empty".to_string(),
                ));
            }
        } else if self.workload.keel.is_some() {
            return Err(PackError::InvalidPackage(
                "[workload.keel] requires the keel.guest/1 profile".to_string(),
            ));
        }

        if self.workload.profile == "actr.component/1" {
            let mut seen = BTreeSet::new();
            for capability in self
                .host
                .required_capabilities
                .iter()
                .chain(&self.host.optional_capabilities)
            {
                let valid = capability.split('.').all(|segment| {
                    let mut bytes = segment.bytes();
                    bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
                        && bytes.all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                });
                if !valid {
                    return Err(PackError::InvalidPackage(format!(
                        "invalid actr.component/1 capability ID `{capability}`"
                    )));
                }
                if !seen.insert(capability) {
                    return Err(PackError::InvalidPackage(format!(
                        "duplicate actr.component/1 capability ID `{capability}`"
                    )));
                }
            }
            let requires = |id| {
                self.host
                    .required_capabilities
                    .iter()
                    .any(|capability| capability == id)
            };
            if requires(WASI_DATA_READ_ONLY) && requires(WASI_DATA_READ_WRITE) {
                return Err(PackError::InvalidPackage(format!(
                    "`{WASI_DATA_READ_ONLY}` and `{WASI_DATA_READ_WRITE}` are mutually exclusive"
                )));
            }
        }

        if self.files.is_empty() {
            return Err(PackError::InvalidPackage(
                "files must declare at least the workload entry".to_string(),
            ));
        }
        if self.files.len() > DEFAULT_MAX_VERIFIED_ENTRIES {
            return Err(PackError::InvalidPackage(format!(
                "manifest declares {} files, exceeds limit {}",
                self.files.len(),
                DEFAULT_MAX_VERIFIED_ENTRIES
            )));
        }
        let mut file_roles = BTreeMap::new();
        for file in &self.files {
            validate_package_path(&file.path)?;
            if file_roles
                .insert(file.path.as_str(), file.role.as_str())
                .is_some()
            {
                return Err(PackError::InvalidPackage(format!(
                    "manifest declares duplicate file `{}`",
                    file.path
                )));
            }
            validate_sha256(&file.sha256)?;
        }
        let workload_file = self.workload_file()?;
        if workload_file.role != "workload" {
            return Err(PackError::InvalidPackage(format!(
                "workload entry `{}` must have role `workload`",
                workload_file.path
            )));
        }
        if self.workload.profile == "actr.component/1"
            && self
                .files
                .iter()
                .filter(|file| file.role == "workload")
                .count()
                != 1
        {
            return Err(PackError::InvalidPackage(
                "actr.component/1 requires exactly one file with role `workload`".to_string(),
            ));
        }
        let require_role = |path: Option<&str>, role: &str| {
            if let Some(path) = path
                && file_roles.get(path).copied() != Some(role)
            {
                return Err(PackError::InvalidPackage(format!(
                    "file `{path}` must be declared with role `{role}`"
                )));
            }
            Ok(())
        };
        if let Some(keel) = &self.workload.keel {
            require_role(keel.capabilities.as_deref(), "profile")?;
            require_role(keel.contract.as_deref(), "contract")?;
        }
        for dependency in self.dependencies.values() {
            require_role(dependency.contract.as_deref(), "contract")?;
        }
        self.rpc_contract()?;
        validate_oci_manifest(self)?;
        Ok(())
    }
}

fn validate_package_path(path: &str) -> Result<(), PackError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(PackError::InvalidPackage(format!(
            "invalid package path `{path}`"
        )));
    }
    if matches!(path, "manifest.toml" | "manifest.sig") {
        return Err(PackError::InvalidPackage(format!(
            "reserved package path `{path}` cannot be a payload"
        )));
    }
    Ok(())
}

fn validate_sha256(value: &str) -> Result<(), PackError> {
    if value.len() != 64 || !value.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return Err(PackError::InvalidPackage(
            "files[].sha256 must be a 64-character SHA-256 hex string".to_string(),
        ));
    }
    Ok(())
}

pub struct ActrPackOptions {
    pub manifest: ActrPackageManifest,
    pub payloads: BTreeMap<String, Vec<u8>>,
    pub signing_key: SigningKey,
}

pub fn pack_actr_package(options: &ActrPackOptions) -> Result<Vec<u8>, PackError> {
    let mut manifest = options.manifest.clone();
    if manifest.workload.profile == CONTAINER_PROFILE {
        return Err(PackError::InvalidPackage(
            "OCI requires the file-backed packer".into(),
        ));
    }
    let declared: BTreeSet<_> = manifest
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    let supplied: BTreeSet<_> = options.payloads.keys().map(String::as_str).collect();
    if declared != supplied {
        return Err(PackError::InvalidPackage(
            "manifest files and supplied payload paths differ".to_string(),
        ));
    }
    for file in &mut manifest.files {
        let bytes = options
            .payloads
            .get(&file.path)
            .ok_or_else(|| PackError::InvalidPackage(format!("missing payload `{}`", file.path)))?;
        file.size = bytes.len() as u64;
        file.sha256 = sha256_hex(bytes);
    }
    manifest.signature.algorithm = "ed25519".to_string();
    manifest.signature.key_id =
        crate::compute_key_id(&options.signing_key.verifying_key().to_bytes());
    let manifest_toml = manifest.to_toml()?;
    crate::egress::validate_privacy_contract(&manifest, |path| {
        options
            .payloads
            .get(path)
            .map(Vec::as_slice)
            .ok_or_else(|| {
                PackError::InvalidPackage(format!("missing Privacy Contract input `{path}`"))
            })
    })?;
    let signature = options
        .signing_key
        .sign(manifest_toml.as_bytes())
        .to_bytes();

    let cursor = Cursor::new(Vec::new());
    let mut archive = zip::ZipWriter::new(cursor);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    archive.start_file("manifest.toml", stored)?;
    archive.write_all(manifest_toml.as_bytes())?;
    archive.start_file("manifest.sig", stored)?;
    archive.write_all(&signature)?;
    for file in &manifest.files {
        archive.start_file(&file.path, stored)?;
        archive.write_all(&options.payloads[&file.path])?;
    }
    Ok(archive.finish()?.into_inner())
}

#[derive(Debug, Clone)]
pub struct InspectedActrPackage {
    pub manifest: ActrPackageManifest,
    pub manifest_raw: Vec<u8>,
    pub signature_raw: Vec<u8>,
}

pub fn inspect_actr_package(bytes: &[u8]) -> Result<InspectedActrPackage, PackError> {
    inspect_actr_package_bounded(
        bytes,
        DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
        DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
    )
}

pub fn inspect_actr_package_bounded(
    bytes: &[u8],
    max_entry_bytes: usize,
    max_total_bytes: usize,
) -> Result<InspectedActrPackage, PackError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    check_central_directory(bytes, archive.central_directory_start(), archive.len())?;
    inspect_actr_package_archive(&mut archive, max_entry_bytes, max_total_bytes)
}

/// Read unverified metadata from a file-backed `actr-package/2` archive.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_actr_package_file_manifest(
    file: &std::fs::File,
) -> Result<ActrPackageManifest, PackError> {
    let mut archive = crate::oci::open_zip(file)?;
    read_actr_package_manifest(&mut archive)
        .map(|(manifest, _)| manifest)
        .map_err(|error| {
            PackError::InvalidPackage(format!("expected an actr-package/2 manifest: {error}"))
        })
}

/// Verify a file-backed, non-container `actr-package/2` archive.
#[cfg(not(target_arch = "wasm32"))]
pub fn verify_actr_package_file(
    file: &std::fs::File,
    key: &VerifyingKey,
    limit: usize,
) -> Result<InspectedActrPackage, PackError> {
    if file.metadata()?.len() > limit as u64 {
        return Err(PackError::InvalidPackage(
            "archive exceeds its byte limit".into(),
        ));
    }
    let inspected = inspect_actr_package_archive(&mut crate::oci::open_zip(file)?, limit, limit)?;
    inspected.verify_signature(key)?;
    let manifest = &inspected.manifest;
    crate::ValidatedActrIdentity::from_actr_type(actr_protocol::ActrType {
        publisher: manifest.actr.publisher.clone(),
        name: manifest.actr.name.clone(),
        version: manifest.actr.version.clone(),
    })
    .map_err(|error| PackError::InvalidPackage(error.to_string()))?;
    manifest.read_privacy_contract_with(|path| {
        manifest.read_declared_file_from(file, path, DEFAULT_MAX_VERIFIED_ENTRY_BYTES)
    })?;
    Ok(inspected)
}

pub(crate) fn read_actr_package_manifest(
    archive: &mut zip::ZipArchive<impl Read + Seek>,
) -> Result<(ActrPackageManifest, Vec<u8>), PackError> {
    let raw = read_zip_entry_bounded(archive, "manifest.toml", MAX_MANIFEST_BYTES)
        .map_err(required_manifest)?;
    let source = std::str::from_utf8(&raw)
        .map_err(|error| PackError::ManifestParseError(error.to_string()))?;
    let manifest = ActrPackageManifest::from_toml(source)?;
    Ok((manifest, raw))
}

pub(crate) fn inspect_actr_package_archive(
    archive: &mut zip::ZipArchive<impl Read + Seek>,
    max_entry_bytes: usize,
    max_total_bytes: usize,
) -> Result<InspectedActrPackage, PackError> {
    let (manifest, manifest_raw) = read_actr_package_manifest(archive)?;
    let signature_raw = read_zip_entry_bounded(archive, "manifest.sig", MAX_SIGNATURE_BYTES)
        .map_err(required_signature)?;
    if signature_raw.len() != 64 {
        return Err(PackError::SignatureVerificationFailed(format!(
            "manifest.sig must be exactly 64 bytes, got {}",
            signature_raw.len()
        )));
    }
    if manifest.workload.profile == CONTAINER_PROFILE {
        return Err(PackError::InvalidPackage(
            "OCI requires file-backed verification".into(),
        ));
    }
    if archive.len() != manifest.files.len() + 2 {
        return Err(PackError::InvalidPackage(
            "ZIP payload entries do not exactly match manifest files".into(),
        ));
    }
    let declared: BTreeSet<_> = manifest
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    let mut archive_names = BTreeSet::new();
    let mut payload_names = BTreeSet::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let name = entry.name()?.into_owned();
        if entry.compression() != CompressionMethod::Stored {
            return Err(PackError::InvalidPackage(format!(
                "ZIP entry `{name}` must use STORE compression"
            )));
        }
        validate_archive_name(&name)?;
        if !archive_names.insert(name.clone()) {
            return Err(PackError::InvalidPackage(format!(
                "ZIP contains duplicate entry `{name}`"
            )));
        }
        if !matches!(name.as_str(), "manifest.toml" | "manifest.sig") {
            payload_names.insert(name);
        }
    }
    if declared != payload_names.iter().map(String::as_str).collect() {
        return Err(PackError::InvalidPackage(
            "ZIP payload entries do not exactly match manifest files".to_string(),
        ));
    }

    let mut consumed = 0usize;
    for file in &manifest.files {
        let remaining = max_total_bytes.saturating_sub(consumed);
        let allowed = max_entry_bytes.min(remaining);
        let (actual_hash, actual_size) = sha256_zip_entry_bounded(archive, &file.path, allowed)?;
        if actual_size as u64 != file.size {
            return Err(PackError::InvalidPackage(format!(
                "file size mismatch for `{}`",
                file.path
            )));
        }
        if actual_hash != file.sha256.to_ascii_lowercase() {
            return Err(PackError::ResourceHashMismatch {
                path: file.path.clone(),
            });
        }
        consumed = consumed
            .checked_add(actual_size)
            .ok_or_else(|| PackError::InvalidPackage("payload size overflows usize".to_string()))?;
    }

    Ok(InspectedActrPackage {
        manifest,
        manifest_raw,
        signature_raw,
    })
}

// ZipArchive indexes entries by raw name. Count the records before trusting
// that index, since identical names would otherwise collapse into one entry.
fn check_central_directory(
    bytes: &[u8],
    offset: u64,
    unique_entries: usize,
) -> Result<(), PackError> {
    const SIGNATURE: &[u8] = b"PK\x01\x02";
    const HEADER_BYTES: usize = 46;
    let invalid_directory = || PackError::InvalidPackage("invalid ZIP central directory".into());
    let mut directory = usize::try_from(offset)
        .ok()
        .and_then(|offset| bytes.get(offset..))
        .ok_or_else(invalid_directory)?;
    for _ in 0..unique_entries {
        let header = directory
            .get(..HEADER_BYTES)
            .filter(|header| header.starts_with(SIGNATURE))
            .ok_or_else(invalid_directory)?;
        // The fixed header stores the lengths of the name, extra field and comment.
        let variable_bytes = [28, 30, 32]
            .into_iter()
            .map(|i| usize::from(u16::from_le_bytes([header[i], header[i + 1]])))
            .sum::<usize>();
        directory = directory
            .get(HEADER_BYTES + variable_bytes..)
            .ok_or_else(invalid_directory)?;
    }
    if directory.starts_with(SIGNATURE) {
        return Err(PackError::InvalidPackage(
            "ZIP contains duplicate central directory entries".into(),
        ));
    }
    Ok(())
}

/// Verify the signature and declared contents of one actr package.
pub fn verify_actr_package(
    bytes: &[u8],
    public_key: &VerifyingKey,
) -> Result<InspectedActrPackage, PackError> {
    verify_actr_package_bounded(bytes, public_key, DEFAULT_MAX_VERIFIED_ENTRY_BYTES)
}

pub(crate) fn verify_actr_package_bounded(
    bytes: &[u8],
    public_key: &VerifyingKey,
    max_payload_bytes: usize,
) -> Result<InspectedActrPackage, PackError> {
    let inspected = inspect_actr_package_bounded(bytes, max_payload_bytes, max_payload_bytes)?;
    inspected.verify_signature(public_key)?;
    inspected
        .manifest
        .read_privacy_contract(bytes, max_payload_bytes)?;
    Ok(inspected)
}

impl InspectedActrPackage {
    /// Authenticate the exact manifest bytes with a trusted publisher key.
    pub fn verify_signature(&self, public_key: &VerifyingKey) -> Result<(), PackError> {
        let signature_bytes: [u8; 64] = self.signature_raw.as_slice().try_into().map_err(|_| {
            PackError::SignatureVerificationFailed("manifest.sig has invalid length".to_string())
        })?;
        public_key
            .verify_strict(&self.manifest_raw, &Signature::from_bytes(&signature_bytes))
            .map_err(|error| {
                PackError::SignatureVerificationFailed(format!(
                    "Ed25519 verification failed: {error}"
                ))
            })?;
        let actual_key_id = crate::compute_key_id(&public_key.to_bytes());
        if self.manifest.signature.key_id != actual_key_id {
            return Err(PackError::SignatureVerificationFailed(format!(
                "signature.key-id does not match verifying key: expected `{actual_key_id}`"
            )));
        }
        Ok(())
    }
}

pub fn read_actr_package_file(
    bytes: &[u8],
    inspected: &InspectedActrPackage,
    path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, PackError> {
    inspected
        .manifest
        .read_declared_file(bytes, path, max_bytes)
}

pub fn read_actr_workload(
    bytes: &[u8],
    inspected: &InspectedActrPackage,
) -> Result<Vec<u8>, PackError> {
    read_actr_package_file(
        bytes,
        inspected,
        &inspected.manifest.workload.entry,
        DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
    )
}

fn validate_archive_name(name: &str) -> Result<(), PackError> {
    if matches!(name, "manifest.toml" | "manifest.sig") {
        Ok(())
    } else {
        validate_package_path(name)
    }
}

fn required_manifest(error: PackError) -> PackError {
    match error {
        PackError::ZipError(zip::result::ZipError::FileNotFound) => PackError::ManifestNotFound,
        other => other,
    }
}

fn required_signature(error: PackError) -> PackError {
    match error {
        PackError::ZipError(zip::result::ZipError::FileNotFound) => PackError::SignatureNotFound,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::OsRng;

    fn manifest() -> ActrPackageManifest {
        ActrPackageManifest {
            format: ACTR_PACKAGE_FORMAT_V2.to_string(),
            actr: ActrDescriptor {
                publisher: "actrium".to_string(),
                name: "echo-ui".to_string(),
                version: "0.1.0".to_string(),
            },
            workload: WorkloadDescriptor {
                profile: KEEL_GUEST_PROFILE_V1.to_string(),
                entry: "workload/guest.js".to_string(),
                rpc_contract: None,
                oci: None,
                keel: Some(KeelGuestDescriptor {
                    runtime: "js".to_string(),
                    guest_api: KEEL_GUEST_PROFILE_V1.to_string(),
                    capabilities: None,
                    contract: None,
                }),
            },
            host: HostRequirements {
                profile: "actr.host/1".to_string(),
                api: "^1.0.0".to_string(),
                required_capabilities: vec!["actr.call".to_string(), "ui.render".to_string()],
                optional_capabilities: Vec::new(),
            },
            dependencies: BTreeMap::new(),
            extensions: PackageExtensions {
                actrium: Some(ActriumExtension {
                    title: Some("Echo".to_string()),
                    ..ActriumExtension::default()
                }),
            },
            signature: SignatureDescriptor {
                algorithm: "ed25519".to_string(),
                key_id: "placeholder".to_string(),
            },
            files: vec![PackageFileEntry {
                path: "workload/guest.js".to_string(),
                role: "workload".to_string(),
                media_type: "text/javascript".to_string(),
                size: 0,
                sha256: "0".repeat(64),
            }],
        }
    }

    #[test]
    fn round_trip_keel_guest_package() {
        let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
        let options = ActrPackOptions {
            manifest: manifest(),
            payloads: BTreeMap::from([(
                "workload/guest.js".to_string(),
                b"globalThis.echo = true;".to_vec(),
            )]),
            signing_key: key.clone(),
        };
        let package = pack_actr_package(&options).unwrap();
        let verified = verify_actr_package(&package, &key.verifying_key()).unwrap();
        assert_eq!(verified.manifest.workload.profile, KEEL_GUEST_PROFILE_V1);
        assert_eq!(
            read_actr_workload(&package, &verified).unwrap(),
            b"globalThis.echo = true;"
        );
    }

    #[test]
    fn component_capability_ids_are_validated() {
        let source = include_str!("../tests/fixtures/registration-v2.toml");
        let valid = ActrPackageManifest::from_toml(source).unwrap();
        for id in ["", ".wasi", "wasi..data", "Wasi.data", "wasi.data_foo"] {
            let mut manifest = valid.clone();
            manifest.host.required_capabilities = vec![id.into()];
            assert!(
                manifest
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("invalid")
            );
        }
        let mut duplicate = valid.clone();
        duplicate.host.required_capabilities =
            vec![WASI_DATA_READ_ONLY.into(), WASI_DATA_READ_ONLY.into()];
        assert!(
            duplicate
                .validate()
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
        duplicate.host.required_capabilities = vec![WASI_DATA_READ_ONLY.into()];
        duplicate.host.optional_capabilities = vec![WASI_DATA_READ_ONLY.into()];
        assert!(
            duplicate
                .validate()
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );

        let mut conflicting = valid;
        conflicting.host.required_capabilities =
            vec![WASI_DATA_READ_ONLY.into(), WASI_DATA_READ_WRITE.into()];
        assert!(
            conflicting
                .validate()
                .unwrap_err()
                .to_string()
                .contains("mutually exclusive")
        );
    }

    #[cfg(all(feature = "profile-validation", not(target_arch = "wasm32")))]
    #[test]
    fn validates_product_v1_proto_imports_in_signed_archives() {
        let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
        let verify_profile = |package: &[u8]| {
            verify_actr_package(package, &key.verifying_key())?
                .manifest
                .validate_workload_payload(package)
        };
        let mut manifest = manifest();
        manifest.workload.keel.as_mut().unwrap().capabilities =
            Some("workload/capabilities.json".into());
        manifest.dependencies.insert(
            "service".into(),
            ActrDependency {
                actr: "example.com/echo".into(),
                version: "=1.0.0".into(),
                contract: Some("contracts/service.proto".into()),
                required: true,
            },
        );
        for (path, role, media_type) in [
            ("workload/capabilities.json", "profile", "application/json"),
            ("contracts/service.proto", "contract", "text/plain"),
            ("contracts/shared.proto", "contract", "text/plain"),
        ] {
            manifest.files.push(PackageFileEntry {
                path: path.into(),
                role: role.into(),
                media_type: media_type.into(),
                size: 0,
                sha256: "0".repeat(64),
            });
        }
        let mut options = ActrPackOptions {
            manifest,
            signing_key: key.clone(),
            payloads: BTreeMap::from([
                ("workload/guest.js".into(), b"globalThis.echo = true;".to_vec()),
                (
                    "workload/capabilities.json".into(),
                    br#"{"schemaVersion":1,"keelApi":"1.0","guestEntry":"workload/guest.js","imports":["host:service"]}"#.to_vec(),
                ),
                (
                    "contracts/shared.proto".into(),
                    br#"syntax = "proto3"; package shared; message Request {}"#.to_vec(),
                ),
            ]),
        };

        // Import-like text in comments must not reject a self-contained contract.
        options.payloads.insert(
            "contracts/service.proto".into(),
            br#"syntax = "proto3";
// import "unused.proto";
message Request {}
service Echo { rpc Echo(Request) returns (Request); }
"#
            .to_vec(),
        );
        let package = pack_actr_package(&options).unwrap();
        verify_profile(&package).unwrap();

        // Import-free syntax can still contain unresolved RPC or field types.
        for source in [
            r#"syntax = "proto3"; service Echo { rpc Echo(Missing) returns (Missing); }"#,
            r#"syntax = "proto3"; message Request { Missing value = 1; }
service Echo { rpc Echo(Request) returns (Request); }"#,
        ] {
            options
                .payloads
                .insert("contracts/service.proto".into(), source.as_bytes().to_vec());
            let package = pack_actr_package(&options).unwrap();
            let error = verify_profile(&package).unwrap_err().to_string();
            assert!(error.contains("invalid Service Proto"), "{error}");
        }

        // The imported file is present and signed, but the profile requires one
        // self-contained RPC Proto. Inline and public/weak imports also count.
        for import in [
            r#"import "shared.proto";"#,
            r#"import public "shared.proto";"#,
            r#"import weak "shared.proto";"#,
        ] {
            let source = format!(
                r#"syntax = "proto3"; /* dependency */ {import}
service Echo {{ rpc Echo(shared.Request) returns (shared.Request); }}
"#
            );
            options
                .payloads
                .insert("contracts/service.proto".into(), source.into_bytes());
            let package = pack_actr_package(&options).unwrap();
            let error = verify_profile(&package).unwrap_err().to_string();
            assert!(error.contains("imports are unsupported"), "{error}");
            assert!(error.contains("contracts/service.proto"), "{error}");
        }

        // Declaring the Service dependency is enough to require validation,
        // including Guests that do not import the host:service module.
        options.payloads.insert(
            "workload/capabilities.json".into(),
            br#"{"schemaVersion":1,"keelApi":"1.0","guestEntry":"workload/guest.js","imports":[]}"#
                .to_vec(),
        );
        let package = pack_actr_package(&options).unwrap();
        assert!(
            verify_profile(&package)
                .unwrap_err()
                .to_string()
                .contains("imports are unsupported")
        );
        options
            .manifest
            .workload
            .keel
            .as_mut()
            .unwrap()
            .capabilities = None;
        let package = pack_actr_package(&options).unwrap();
        assert!(
            verify_profile(&package)
                .unwrap_err()
                .to_string()
                .contains("imports are unsupported")
        );
    }

    #[test]
    fn runtime_verification_preserves_signed_source_and_bounds_payloads() {
        let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
        let payload = b"globalThis.echo = true;";
        let mut manifest = manifest();
        manifest.signature.key_id = crate::compute_key_id(key.verifying_key().as_bytes());
        manifest.files[0].size = payload.len() as u64;
        manifest.files[0].sha256 = sha256_hex(payload);
        let source = format!(
            "# Keep this signed comment\n\n{}",
            manifest.to_toml().unwrap()
        );
        let signature = key.sign(source.as_bytes()).to_bytes();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (path, content) in [
            ("manifest.toml", source.as_bytes()),
            ("manifest.sig", signature.as_slice()),
            (manifest.workload.entry.as_str(), payload.as_slice()),
        ] {
            writer.start_file(path, options).unwrap();
            writer.write_all(content).unwrap();
        }
        let package = writer.finish().unwrap().into_inner();
        let verified =
            crate::verify_runtime_package_bounded(&package, &key.verifying_key(), payload.len())
                .unwrap();
        assert!(matches!(
            verified.manifest,
            crate::RuntimePackageManifest::V2(_)
        ));
        assert_eq!(verified.manifest_raw, source.as_bytes());
        assert_eq!(verified.sig_raw, signature);
        assert!(
            crate::verify_runtime_package_bounded(
                &package,
                &key.verifying_key(),
                payload.len() - 1
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_undeclared_payload() {
        let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
        let verifying_key = key.verifying_key();
        let options = ActrPackOptions {
            manifest: manifest(),
            payloads: BTreeMap::from([("workload/guest.js".to_string(), b"guest".to_vec())]),
            signing_key: key,
        };
        let package = pack_actr_package(&options).unwrap();
        let mut writer = zip::ZipWriter::new_append(Cursor::new(package)).unwrap();
        writer
            .start_file(
                "undeclared.txt",
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(b"undeclared payload").unwrap();
        let package = writer.finish().unwrap().into_inner();
        let error = verify_actr_package(&package, &verifying_key).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("ZIP payload entries do not exactly match manifest files")
        );

        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&package).unwrap();
            let error = verify_actr_package_file(&file, &verifying_key, package.len()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("ZIP payload entries do not exactly match manifest files")
            );
        }
    }

    #[test]
    fn rejects_path_traversal() {
        let mut manifest = manifest();
        manifest.files[0].path = "../guest.js".to_string();
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn rejects_legacy_publisher_key_with_rename_hint() {
        let source = manifest()
            .to_toml()
            .unwrap()
            .replace("publisher = ", "manufacturer = ");
        let error = ActrPackageManifest::from_toml(&source)
            .unwrap_err()
            .to_string();
        assert!(error.contains("[actr]"), "{error}");
        assert!(error.contains("actr.publisher"), "{error}");
    }

    #[test]
    fn rejects_superseded_format() {
        let source = manifest()
            .to_toml()
            .unwrap()
            .replace(ACTR_PACKAGE_FORMAT_V2, ACTR_PACKAGE_FORMAT_V1);
        let error = ActrPackageManifest::from_toml(&source)
            .unwrap_err()
            .to_string();
        assert!(error.contains(ACTR_PACKAGE_FORMAT_V2), "{error}");
    }
}
