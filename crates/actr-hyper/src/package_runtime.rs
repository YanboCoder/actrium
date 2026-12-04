//! Validate v2 workload requirements and signed dependency locks.

use std::str::FromStr;

use actr_config::{WasiDataAccess, lock::LockFile};
use actr_pack::{ActrPackageManifest, egress::EgressPermissions};
use actr_protocol::ActrType;
use semver::{Version, VersionReq};

use crate::config::WasiDataGrant;
use crate::error::{HyperError, HyperResult};

const V2_LOCK_PATH: &str = "manifest.lock.toml";

pub(crate) fn validate_native_host(manifest: &ActrPackageManifest) -> HyperResult<()> {
    if manifest.workload.profile != "actr.native/1" || manifest.host.profile != "actr.host/1" {
        return Err(HyperError::InvalidManifest(
            "unsupported native workload or host profile".into(),
        ));
    }
    validate_host_api(&manifest.host.api)?;
    if !manifest.host.required_capabilities.is_empty()
        || !manifest.host.optional_capabilities.is_empty()
    {
        return Err(HyperError::InvalidManifest(
            "actr.native/1 does not support host capabilities".into(),
        ));
    }
    Ok(())
}

pub(crate) use actr_pack::actr_package::{WASI_DATA_READ_ONLY, WASI_DATA_READ_WRITE};

pub(crate) fn resolve_component_host_grants<'a>(
    manifest: &ActrPackageManifest,
    configured_wasi_data: Option<WasiDataGrant<'a>>,
    scoped_egress: Option<&EgressPermissions>,
) -> HyperResult<Option<WasiDataGrant<'a>>> {
    if manifest.workload.profile != "actr.component/1" || manifest.host.profile != "actr.host/1" {
        return Err(HyperError::InvalidManifest(format!(
            "unsupported native workload/host profile combination: {} / {}",
            manifest.workload.profile, manifest.host.profile
        )));
    }
    validate_host_api(&manifest.host.api)?;
    if !manifest.host.optional_capabilities.is_empty() {
        return Err(HyperError::InvalidManifest(
            "actr.component/1 does not support optional capability discovery".into(),
        ));
    }
    let mut requested = None;
    for capability in &manifest.host.required_capabilities {
        let access = match capability.as_str() {
            WASI_DATA_READ_ONLY => WasiDataAccess::ReadOnly,
            WASI_DATA_READ_WRITE => WasiDataAccess::ReadWrite,
            "actr.receive" if scoped_egress.is_some() => continue,
            actr_pack::egress::HTTPS_CAPABILITY
                if scoped_egress.is_some_and(|scope| !scope.https.is_empty()) =>
            {
                continue;
            }
            actr_pack::egress::ACTR_CALL_CAPABILITY
                if scoped_egress.is_some_and(|scope| !scope.actr.is_empty()) =>
            {
                continue;
            }

            _ => {
                return Err(HyperError::InvalidManifest(format!(
                    "unsupported actr.component/1 required capability `{capability}`"
                )));
            }
        };
        if requested.replace((capability, access)).is_some() {
            return Err(HyperError::InvalidManifest(format!(
                "`{WASI_DATA_READ_ONLY}` and `{WASI_DATA_READ_WRITE}` are mutually exclusive"
            )));
        }
    }
    let Some((capability, access)) = requested else {
        if configured_wasi_data.is_some() {
            tracing::warn!(
                actr_type = %manifest.actr_type(),
                "configured WASI data directory is not mounted at /data because the signed package does not require a WASI data capability; repack and re-sign it with wasi.data.read-only or wasi.data.read-write"
            );
        }
        return Ok(None);
    };
    let grant = configured_wasi_data.ok_or_else(|| {
        HyperError::Config(format!(
            "required capability `{capability}` has no directory grant; configure `[hyper].wasi_data_dir` and allow it in the Host"
        ))
    })?;
    if access == WasiDataAccess::ReadWrite && grant.access == WasiDataAccess::ReadOnly {
        return Err(HyperError::Config(format!(
            "required capability `{capability}` needs read-write access, but the Host granted only read-only access to `/data`"
        )));
    }
    Ok(Some(WasiDataGrant {
        directory: grant.directory,
        access,
    }))
}

fn validate_host_api(api: &str) -> HyperResult<()> {
    let host_api = Version::new(1, 0, 0);
    let requirement = VersionReq::parse(api)
        .map_err(|e| HyperError::InvalidManifest(format!("invalid host.api: {e}")))?;
    if !requirement.matches(&host_api) {
        return Err(HyperError::InvalidManifest(format!(
            "native host API {host_api} does not satisfy {api}"
        )));
    }
    Ok(())
}

pub(crate) fn parse_lock(bytes: &[u8]) -> HyperResult<LockFile> {
    let raw = std::str::from_utf8(bytes).map_err(|e| {
        HyperError::InvalidManifest(format!("manifest.lock.toml is not valid UTF-8: {e}"))
    })?;
    LockFile::from_str(raw).map_err(|e| {
        HyperError::InvalidManifest(format!("failed to parse manifest.lock.toml: {e}"))
    })
}

/// Verify a v2 archive’s signed dependency lock against its manifest and RPC contracts.
pub fn read_v2_lock(
    bytes: &[u8],
    manifest: &ActrPackageManifest,
    max_bytes: usize,
) -> HyperResult<Option<LockFile>> {
    read_v2_lock_with(manifest, |path| {
        manifest
            .read_declared_file(bytes, path, max_bytes)
            .map_err(|e| HyperError::InvalidManifest(e.to_string()))
    })
}

/// Read and validate lock metadata using a reader for the authenticated package files.
pub fn read_v2_lock_with(
    manifest: &ActrPackageManifest,
    read: impl Fn(&str) -> HyperResult<Vec<u8>>,
) -> HyperResult<Option<LockFile>> {
    let mut lock = None;
    for file in &manifest.files {
        if file.path == V2_LOCK_PATH && file.role == "lock" {
            lock = Some(parse_lock(&read(V2_LOCK_PATH)?)?);
        } else if file.path == V2_LOCK_PATH || file.role == "lock" {
            return Err(HyperError::InvalidManifest(
                "v2 dependency lock must be manifest.lock.toml with role `lock`".into(),
            ));
        }
    }
    if let Some(lock) = &lock {
        lock.validate_aliases()
            .map_err(|e| HyperError::InvalidManifest(format!("invalid packaged lock: {e}")))?;
        for entry in &lock.dependencies {
            let declared = manifest.dependencies.get(&entry.alias).ok_or_else(|| {
                HyperError::InvalidManifest(format!(
                    "undeclared dependency alias `{}` in lock",
                    entry.alias
                ))
            })?;
            let actr_type = ActrType::from_string_repr(&entry.actr_type)
                .map_err(|e| HyperError::InvalidManifest(e.to_string()))?;
            let version = Version::parse(&actr_type.version)
                .map_err(|e| HyperError::InvalidManifest(e.to_string()))?;
            let constraint = VersionReq::parse(&declared.version).map_err(|e| {
                HyperError::InvalidManifest(format!(
                    "invalid dependency `{}` version: {e}",
                    entry.alias
                ))
            })?;
            if declared.actr != format!("{}/{}", actr_type.publisher, actr_type.name)
                || !constraint.matches(&version)
            {
                return Err(HyperError::InvalidManifest(format!(
                    "locked actr `{}` does not satisfy dependency `{}`",
                    entry.actr_type, entry.alias
                )));
            }
            if entry.fingerprint.trim().is_empty() {
                return Err(HyperError::InvalidManifest(format!(
                    "dependency `{}` is missing its service fingerprint",
                    entry.alias
                )));
            }
            if let Some(path) = &declared.contract {
                let [locked_proto] = entry.files.as_slice() else {
                    return Err(HyperError::InvalidManifest(format!(
                        "dependency `{}` must lock one self-contained RPC Proto",
                        entry.alias
                    )));
                };
                let content = read(path)?;
                let content = String::from_utf8(content).map_err(|e| {
                    HyperError::InvalidManifest(format!("read contract `{path}`: {e}"))
                })?;
                let spec = actr_service_compat::build_self_contained_service_spec(
                    &entry.name,
                    actr_service_compat::ProtoFile {
                        name: locked_proto
                            .path
                            .rsplit('/')
                            .next()
                            .unwrap_or(&locked_proto.path)
                            .to_owned(),
                        content,
                        path: None,
                    },
                )
                .map_err(|e| {
                    HyperError::InvalidManifest(format!(
                        "dependency `{}` contract: {e}",
                        entry.alias
                    ))
                })?;
                if spec.fingerprint != entry.fingerprint
                    || spec.protobufs[0].fingerprint != locked_proto.fingerprint
                {
                    return Err(HyperError::InvalidManifest(format!(
                        "dependency `{}` contract does not match its signed lock fingerprints",
                        entry.alias
                    )));
                }
            }
        }
    }
    for (alias, dependency) in &manifest.dependencies {
        if dependency.required
            && !lock
                .as_ref()
                .is_some_and(|lock| lock.dependencies.iter().any(|entry| &entry.alias == alias))
        {
            return Err(HyperError::InvalidManifest(format!(
                "required dependency `{alias}` is missing from the signed package lock"
            )));
        }
    }
    Ok(lock)
}

/// Validate the Front's declared Service and any signed lock against the Realm selection.
pub fn validate_realm_front_dependency(
    bytes: &[u8],
    front: &ActrPackageManifest,
    service: &ActrType,
    max_bytes: usize,
) -> HyperResult<()> {
    actr_pack::realm::check_front_service_dependency(front, service)
        .map_err(|error| HyperError::InvalidManifest(error.to_string()))?;
    // The signed Realm selection resolves the Service when the Front has no lock.
    if front
        .files
        .iter()
        .any(|file| file.path == V2_LOCK_PATH || file.role == "lock")
    {
        let lock = read_v2_lock(bytes, front, max_bytes)?;
        let selected = service.to_string_repr();
        if lock
            .as_ref()
            .and_then(|lock| lock.get_dependency_by_alias("service"))
            .map(|entry| entry.actr_type.as_str())
            != Some(selected.as_str())
        {
            return Err(HyperError::InvalidManifest(format!(
                "Front's signed dependency lock must select Realm Service {selected}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use actr_pack::{ActrPackOptions, PackageFileEntry, SignatureDescriptor, WorkloadDescriptor};
    use actr_service_compat::{ProtoFile, build_self_contained_service_spec};
    use std::collections::BTreeMap;

    const CONTRACT: &str = r#"syntax = "proto3";
package echo;
message Request { string message = 1; }
service Echo { rpc Echo(Request) returns (Request); }
"#;

    #[test]
    fn native_profile_rejects_unsupported_host_requirements() {
        let source = include_str!("../../actr-pack/tests/fixtures/registration-v2.toml");
        let mut manifest = ActrPackageManifest::from_toml(source).unwrap();
        manifest.workload.profile = "actr.native/1".into();
        validate_native_host(&manifest).unwrap();
        manifest.host.api = ">=2.0.0".into();
        assert!(validate_native_host(&manifest).is_err());
        manifest.host.api = "^1.0.0".into();
        manifest
            .host
            .required_capabilities
            .push("wasi.data.read-write".into());
        assert!(validate_native_host(&manifest).is_err());
    }

    #[test]
    fn issuer_fixture_matches_the_supported_component_profile() {
        let source = include_str!("../../actr-pack/tests/fixtures/registration-v2.toml");
        let manifest = ActrPackageManifest::from_toml(source).unwrap();
        let registration = actr_pack::RegistrationManifest::parse(source.as_bytes()).unwrap();
        resolve_component_host_grants(&manifest, None, None).unwrap();
        assert_eq!(registration.target(), None);
        assert_eq!(
            registration.actr_type().to_program_identity(),
            manifest.actr_type()
        );

        let mut unsupported = manifest.clone();
        unsupported
            .host
            .required_capabilities
            .push("unsupported.permission".into());
        assert!(resolve_component_host_grants(&unsupported, None, None).is_err());
        unsupported = manifest.clone();
        unsupported
            .host
            .optional_capabilities
            .push("actr.call".into());
        unsupported.validate().unwrap();
        let error = resolve_component_host_grants(&unsupported, None, None).unwrap_err();
        assert!(error.to_string().contains("optional capability discovery"));
        unsupported = manifest.clone();
        unsupported.host.api = ">=2.0.0".into();
        assert!(resolve_component_host_grants(&unsupported, None, None).is_err());
        unsupported = manifest;
        unsupported.workload.profile = "keel.guest/1".into();
        assert!(resolve_component_host_grants(&unsupported, None, None).is_err());
    }

    fn fixture_lock() -> LockFile {
        let spec = build_self_contained_service_spec(
            "Echo",
            ProtoFile {
                name: "echo.proto".into(),
                content: CONTRACT.into(),
                path: None,
            },
        )
        .unwrap();
        LockFile::from_str(&format!(
            r#"
[metadata]
version = 2
generated_at = "2026-11-12T00:00:00Z"
[[dependency]]
name = "Echo"
alias = "echo"
actr_type = "example.com/Echo@1.0.0"
fingerprint = "{}"
cached_at = "2026-11-12T00:00:00Z"
files = [{{ path = "echo/echo.proto", fingerprint = "{}" }}]
"#,
            spec.fingerprint, spec.protobufs[0].fingerprint
        ))
        .unwrap()
    }

    fn signed_fixture(
        lock: LockFile,
        rpc_contract: Option<&str>,
    ) -> (Vec<u8>, ActrPackageManifest) {
        let payloads = BTreeMap::from([
            ("workload/main.wasm".to_owned(), Vec::new()),
            (
                "contracts/dependency.proto".to_owned(),
                CONTRACT.as_bytes().to_vec(),
            ),
            (
                "manifest.lock.toml".to_owned(),
                toml::to_string(&lock).unwrap().into_bytes(),
            ),
        ]);
        let manifest = ActrPackageManifest {
            format: actr_pack::ACTR_PACKAGE_FORMAT_V2.into(),
            actr: actr_pack::ActrDescriptor {
                publisher: "example.com".into(),
                name: "Caller".into(),
                version: "1.0.0".into(),
            },
            workload: WorkloadDescriptor {
                profile: "actr.component/1".into(),
                entry: "workload/main.wasm".into(),
                rpc_contract: rpc_contract.map(str::to_owned),
                keel: None,
                oci: None,
            },
            host: actr_pack::HostRequirements {
                profile: "actr.host/1".into(),
                api: "^1.0.0".into(),
                required_capabilities: vec![],
                optional_capabilities: vec![],
            },
            dependencies: BTreeMap::from([(
                "echo".into(),
                actr_pack::ActrDependency {
                    actr: "example.com/Echo".into(),
                    version: "^1.0.0".into(),
                    contract: Some("contracts/dependency.proto".into()),
                    required: true,
                },
            )]),
            extensions: Default::default(),
            signature: SignatureDescriptor {
                algorithm: "ed25519".into(),
                key_id: "test".into(),
            },
            files: [
                ("workload/main.wasm", "workload"),
                ("contracts/dependency.proto", "contract"),
                ("manifest.lock.toml", "lock"),
            ]
            .into_iter()
            .map(|(path, role)| PackageFileEntry {
                path: path.into(),
                role: role.into(),
                media_type: "application/octet-stream".into(),
                size: 0,
                sha256: "0".repeat(64),
            })
            .collect(),
        };
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let bytes = actr_pack::pack_actr_package(&ActrPackOptions {
            manifest,
            payloads,
            signing_key: key.clone(),
        })
        .unwrap();
        let verified = actr_pack::verify_actr_package(&bytes, &key.verifying_key()).unwrap();
        (bytes, verified.manifest)
    }

    fn verify_lock(lock: LockFile) -> HyperResult<Option<LockFile>> {
        let (bytes, manifest) = signed_fixture(lock, None);
        read_v2_lock(
            &bytes,
            &manifest,
            actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
        )
    }

    #[test]
    fn binds_dependency_contract_to_locked_fingerprints() {
        // The package may rename the contract while retaining its logical lock filename.
        assert!(verify_lock(fixture_lock()).unwrap().is_some());
        for fingerprint in ["", "service_semantic:stale"] {
            let mut lock = fixture_lock();
            lock.dependencies[0].fingerprint = fingerprint.into();
            assert!(verify_lock(lock).is_err());
        }
        let mut lock = fixture_lock();
        lock.dependencies[0].files[0].fingerprint = "semantic:stale".into();
        assert!(verify_lock(lock).is_err());
    }

    #[test]
    fn exports_an_explicit_rpc_contract_shared_with_a_dependency() {
        use crate::service_spec::calculate_v2_service_spec;

        let limit = actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES;
        let (bytes, manifest) = signed_fixture(fixture_lock(), Some("contracts/dependency.proto"));
        assert!(read_v2_lock(&bytes, &manifest, limit).unwrap().is_some());
        let spec = calculate_v2_service_spec(&bytes, &manifest, limit)
            .unwrap()
            .unwrap();
        assert_eq!(spec.name, "Caller");
        assert_eq!(spec.protobufs[0].content, CONTRACT);

        let (bytes, manifest) = signed_fixture(fixture_lock(), None);
        assert!(
            calculate_v2_service_spec(&bytes, &manifest, limit)
                .unwrap()
                .is_none()
        );
    }
}
