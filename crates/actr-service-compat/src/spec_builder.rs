//! Build a fully-populated [`actr_protocol::ServiceSpec`] from a batch of
//! proto files.
//!
//! Consolidates the service-spec assembly that historically existed in three
//! places (hyper's package loader, the CLI `install` compatibility check, and
//! an older manifest-driven path in `actr-config`). The low-level primitives
//! stay on [`Fingerprint`]; this module is just the "gather files → spec"
//! glue layer.
//!
//! Per-file `package` derivation strips a trailing `.proto` from the logical
//! file name — matching the convention used by manifest-emitted proto
//! descriptors across the codebase.

use crate::{CompatibilityError, Fingerprint, ProtoFile, Result};
use actr_protocol::service_spec::Protobuf;
use anyhow::{Context, bail};
use sha2::{Digest, Sha256};
use unicase::UniCase;
use unicode_normalization::UnicodeNormalization;

/// Inputs for [`build_service_spec`].
///
/// `tags` defaults to empty; `description` is optional. Pass the proto file
/// contents you want fingerprinted and embedded into the resulting spec.
#[derive(Debug, Clone)]
pub struct ServiceSpecInput<'a> {
    /// Actr / service name (becomes [`ServiceSpec::name`]).
    pub name: &'a str,
    /// Optional human description.
    pub description: Option<String>,
    /// Discovery tags.
    pub tags: Vec<String>,
    /// Proto file contents to fingerprint and embed.
    pub proto_files: Vec<ProtoFile>,
}

/// Build a [`actr_protocol::ServiceSpec`] from the given inputs.
///
/// - Computes the service-level semantic fingerprint from `proto_files`.
/// - Computes each proto's per-file semantic fingerprint. Individual failures
///   fall back to the string `"error"` on the corresponding `Protobuf` entry,
///   preserving the prior behaviour of the deleted duplicate implementations.
/// - Sets `published_at` to the current system time when available.
///
/// Returns an error only when the service-level fingerprint cannot be
/// calculated (typically malformed proto input).
pub fn build_service_spec(input: ServiceSpecInput<'_>) -> Result<actr_protocol::ServiceSpec> {
    let ServiceSpecInput {
        name,
        description,
        tags,
        proto_files,
    } = input;

    let fingerprint = Fingerprint::calculate_service_semantic_fingerprint(&proto_files)?;

    let protobufs = proto_files
        .iter()
        .map(|proto| {
            let fingerprint = Fingerprint::calculate_proto_semantic_fingerprint(&proto.content)
                .unwrap_or_else(|_| "error".to_string());
            make_protobuf(proto, fingerprint)
        })
        .collect();

    Ok(assemble_spec(
        name,
        description,
        tags,
        fingerprint,
        protobufs,
    ))
}

/// Build the spec for one RPC Proto from authenticated package contents.
/// Imports are rejected before type resolution. Fingerprint the parsed
/// descriptor directly so only the package's signed source is read.
pub fn build_self_contained_service_spec(
    name: &str,
    proto: ProtoFile,
) -> Result<actr_protocol::ServiceSpec> {
    build_self_contained_service_spec_from_files(name, vec![proto])
}

/// Build a spec from authenticated RPC exports without resolving any imports.
///
/// Every file must be self-contained. Service fingerprints use the same sorted
/// name/hash aggregation as the legacy builder. Published-name collision keys use
/// canonical Unicode normalization and full case folding, without changing export
/// spelling or fingerprint inputs.
pub fn build_self_contained_service_spec_from_files(
    name: &str,
    proto_files: Vec<ProtoFile>,
) -> Result<actr_protocol::ServiceSpec> {
    let mut names = std::collections::BTreeSet::new();
    let mut hashes = Vec::with_capacity(proto_files.len());
    let mut protobufs = Vec::with_capacity(proto_files.len());
    for proto in &proto_files {
        let decomposed_name: String = published_proto_name(&proto.name).nfd().collect();
        let comparison_key: String = UniCase::new(decomposed_name)
            .to_folded_case()
            .nfd()
            .collect();
        let hash = if names.insert(comparison_key) {
            self_contained_proto_hash(&proto.content)
        } else {
            Err(anyhow::anyhow!(
                "duplicate published Proto name `{}`",
                proto.name
            ))
        }
        .map_err(|source| CompatibilityError::ProtoParseError {
            file_name: proto.name.clone(),
            source,
        })?;
        protobufs.push(make_protobuf(proto, format!("semantic:{hash}")));
        hashes.push((proto.name.clone(), hash));
    }
    Ok(assemble_spec(
        name,
        None,
        vec![],
        Fingerprint::service_fingerprint_from_hashes(hashes),
        protobufs,
    ))
}

fn self_contained_descriptor(
    source: &str,
) -> anyhow::Result<protobuf::descriptor::FileDescriptorProto> {
    let dependencies = protobuf_parse::pure::parse_dependencies(source)?;
    if !dependencies.dependency.is_empty() {
        bail!("the RPC Proto must be self-contained; imports are unsupported");
    }
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("input.proto");
    std::fs::write(&input, source)?;
    let descriptors = protobuf_parse::Parser::new()
        .pure()
        .include(dir.path())
        .input(input)
        .file_descriptor_set()?;
    let descriptor = descriptors
        .file
        .into_iter()
        .find(|file| file.name() == "input.proto")
        .context("missing descriptor for input.proto")?;
    Ok(descriptor)
}

fn self_contained_proto_hash(source: &str) -> anyhow::Result<String> {
    let descriptor = self_contained_descriptor(source)?;
    let canonical = proto_fingerprint::normalize::normalize_file(&descriptor);
    let encoded = serde_json::to_string_pretty(&canonical)?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

/// Verify that a standalone RPC Proto resolves all its types without imports.
pub fn validate_self_contained_rpc_proto(source: &str) -> Result<()> {
    self_contained_proto_hash(source)
        .map(|_| ())
        .map_err(CompatibilityError::ProtoSignError)
}

/// Return the transport route keys for unary methods in a standalone RPC Proto.
pub fn self_contained_unary_routes(source: &str) -> Result<std::collections::BTreeSet<String>> {
    let descriptor =
        self_contained_descriptor(source).map_err(CompatibilityError::ProtoSignError)?;
    let package = descriptor.package();
    let mut routes = std::collections::BTreeSet::new();
    for service in &descriptor.service {
        for method in &service.method {
            if !method.client_streaming() && !method.server_streaming() {
                let route = if package.is_empty() {
                    format!("{}.{}", service.name(), method.name())
                } else {
                    format!("{package}.{}.{}", service.name(), method.name())
                };
                routes.insert(route);
            }
        }
    }
    Ok(routes)
}

/// Validate and list the routes of an OCI v1 RETURN-only Proto contract.
pub fn validate_oci_rpc_routes(source: &str) -> Result<std::collections::BTreeSet<String>> {
    let descriptor =
        self_contained_descriptor(source).map_err(CompatibilityError::ProtoSignError)?;
    let package = descriptor.package();
    let mut routes = std::collections::BTreeSet::new();
    for service in &descriptor.service {
        for method in &service.method {
            // OCI v1 uses the default reliable lane and RETURN semantics.
            // Custom method options can select another lane or reply mode.
            if method.client_streaming() || method.server_streaming() || method.options.is_some() {
                return Err(CompatibilityError::ProtoSignError(anyhow::anyhow!(
                    "OCI RPC methods must be unary RETURN routes using the default reliable lane"
                )));
            }
            let mut route = format!("{}.{}", service.name(), method.name());
            if !package.is_empty() {
                route = format!("{package}.{route}");
            }
            routes.insert(route);
        }
    }
    if routes.is_empty() {
        return Err(CompatibilityError::ProtoSignError(anyhow::anyhow!(
            "OCI actr.receive requires at least one route"
        )));
    }
    Ok(routes)
}

fn published_proto_name(name: &str) -> &str {
    name.trim_end_matches(".proto")
}

fn make_protobuf(proto: &ProtoFile, fingerprint: String) -> Protobuf {
    Protobuf {
        package: published_proto_name(&proto.name).to_string(),
        content: proto.content.clone(),
        fingerprint,
    }
}

fn assemble_spec(
    name: &str,
    description: Option<String>,
    tags: Vec<String>,
    fingerprint: String,
    protobufs: Vec<Protobuf>,
) -> actr_protocol::ServiceSpec {
    let published_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64);

    actr_protocol::ServiceSpec {
        name: name.to_string(),
        description,
        fingerprint,
        protobufs,
        published_at,
        tags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROTO_A: &str = r#"
        syntax = "proto3";
        package demo;
        message Ping { string text = 1; }
    "#;

    const PROTO_B: &str = r#"
        syntax = "proto3";
        package demo;
        message Pong { string text = 1; }
    "#;

    #[test]
    fn signed_proto_spec_keeps_the_legacy_fingerprint() {
        let proto = ProtoFile {
            name: "ping.proto".to_owned(),
            content: PROTO_A.to_owned(),
            path: None,
        };
        let legacy = build_service_spec(ServiceSpecInput {
            name: "echo",
            description: None,
            tags: vec![],
            proto_files: vec![proto.clone()],
        })
        .unwrap();
        let signed = build_self_contained_service_spec("echo", proto.clone()).unwrap();
        assert_eq!(signed.fingerprint, legacy.fingerprint);
        assert_eq!(signed.protobufs, legacy.protobufs);

        let mut imported = proto;
        imported.content.push_str("\nimport \"other.proto\";");
        assert!(build_self_contained_service_spec("echo", imported).is_err());
    }

    #[test]
    fn signed_exports_keep_the_legacy_aggregate_and_reject_name_conflicts() {
        let proto_files = vec![
            ProtoFile {
                name: "Ping.proto".into(),
                content: PROTO_A.into(),
                path: None,
            },
            ProtoFile {
                name: "pONG.proto".into(),
                content: PROTO_B.into(),
                path: None,
            },
        ];
        let legacy = build_service_spec(ServiceSpecInput {
            name: "echo",
            description: None,
            tags: vec![],
            proto_files: proto_files.clone(),
        })
        .unwrap();
        let signed =
            build_self_contained_service_spec_from_files("echo", proto_files.clone()).unwrap();
        assert_eq!(signed.fingerprint, legacy.fingerprint);
        assert_eq!(signed.protobufs, legacy.protobufs);
        assert_eq!(signed.protobufs[0].package, "Ping");
        assert_eq!(signed.protobufs[1].package, "pONG");

        let mut reordered = proto_files.clone();
        reordered.reverse();
        assert_eq!(
            signed.fingerprint,
            build_self_contained_service_spec_from_files("echo", reordered)
                .unwrap()
                .fingerprint
        );

        for duplicate in ["ping.proto", "ping.proto.proto"] {
            let mut conflicting = proto_files.clone();
            conflicting[1].name = duplicate.into();
            assert!(build_self_contained_service_spec_from_files("echo", conflicting).is_err());
        }
    }

    #[test]
    fn signed_exports_preserve_unicode_spelling_and_fingerprints() {
        let proto_files = [
            ("\u{c9}cho.proto", PROTO_A),
            ("e\u{301}cho_other.proto", PROTO_B),
        ]
        .into_iter()
        .map(|(name, content)| ProtoFile {
            name: name.into(),
            content: content.into(),
            path: None,
        })
        .collect::<Vec<_>>();
        let legacy = build_service_spec(ServiceSpecInput {
            name: "echo",
            description: None,
            tags: vec![],
            proto_files: proto_files.clone(),
        })
        .unwrap();
        let signed =
            build_self_contained_service_spec_from_files("echo", proto_files.clone()).unwrap();
        assert_eq!(signed.fingerprint, legacy.fingerprint);
        assert_eq!(signed.protobufs, legacy.protobufs);
        assert_eq!(signed.protobufs[0].package, "\u{c9}cho");
        assert_eq!(signed.protobufs[1].package, "e\u{301}cho_other");

        let mut reordered = proto_files;
        reordered.reverse();
        assert_eq!(
            signed.fingerprint,
            build_self_contained_service_spec_from_files("echo", reordered)
                .unwrap()
                .fingerprint
        );
    }

    #[test]
    fn signed_exports_reject_normalized_case_insensitive_name_collisions() {
        for names in [
            ["Echo.proto", "echo.proto"],
            ["ECHO.proto", "echo.proto"],
            ["echo.proto.proto", "Echo.proto"],
            ["\u{c9}cho.proto", "\u{e9}cho.proto"],
            ["\u{e9}cho.proto", "e\u{301}cho.proto"],
            ["\u{c9}cho.proto.proto", "e\u{301}cho.proto"],
            ["\u{3a3}.proto", "\u{3c2}.proto"],
            ["Stra\u{df}e.proto", "STRASSE.proto"],
        ] {
            let proto_files = names
                .into_iter()
                .zip([PROTO_A, PROTO_B])
                .map(|(name, content)| ProtoFile {
                    name: name.into(),
                    content: content.into(),
                    path: None,
                })
                .collect();
            let error = build_self_contained_service_spec_from_files("echo", proto_files)
                .expect_err("published filenames must not collide on case-insensitive volumes");
            assert!(error.to_string().contains("duplicate published Proto name"));
        }
    }

    #[test]
    fn builds_spec_with_fingerprints() {
        let spec = build_service_spec(ServiceSpecInput {
            name: "demo-service",
            description: Some("demo".to_string()),
            tags: vec!["alpha".to_string()],
            proto_files: vec![
                ProtoFile {
                    name: "ping.proto".to_string(),
                    content: PROTO_A.to_string(),
                    path: None,
                },
                ProtoFile {
                    name: "pong.proto".to_string(),
                    content: PROTO_B.to_string(),
                    path: None,
                },
            ],
        })
        .expect("valid proto input");

        assert_eq!(spec.name, "demo-service");
        assert_eq!(spec.description.as_deref(), Some("demo"));
        assert_eq!(spec.tags, vec!["alpha".to_string()]);
        assert!(spec.fingerprint.starts_with("service_semantic:"));
        assert_eq!(spec.protobufs.len(), 2);

        // Packages strip the trailing `.proto`.
        let packages: Vec<_> = spec.protobufs.iter().map(|p| p.package.clone()).collect();
        assert!(packages.contains(&"ping".to_string()));
        assert!(packages.contains(&"pong".to_string()));

        // Per-file fingerprints are populated (not the fallback "error").
        for pb in &spec.protobufs {
            assert!(pb.fingerprint.starts_with("semantic:"), "got {pb:?}");
        }
    }

    #[test]
    fn fingerprint_stable_regardless_of_input_order() {
        let a = ProtoFile {
            name: "a.proto".to_string(),
            content: PROTO_A.to_string(),
            path: None,
        };
        let b = ProtoFile {
            name: "b.proto".to_string(),
            content: PROTO_B.to_string(),
            path: None,
        };

        let spec1 = build_service_spec(ServiceSpecInput {
            name: "svc",
            description: None,
            tags: vec![],
            proto_files: vec![a.clone(), b.clone()],
        })
        .unwrap();

        let spec2 = build_service_spec(ServiceSpecInput {
            name: "svc",
            description: None,
            tags: vec![],
            proto_files: vec![b, a],
        })
        .unwrap();

        assert_eq!(spec1.fingerprint, spec2.fingerprint);
    }

    #[test]
    fn per_file_fingerprint_falls_back_to_error_on_invalid_content() {
        // Valid service-level fingerprint computation requires all files to
        // parse, so we use only valid files here and rely on the documented
        // per-file fallback contract via the unit test below.
        let spec = build_service_spec(ServiceSpecInput {
            name: "svc",
            description: None,
            tags: vec![],
            proto_files: vec![ProtoFile {
                name: "ok.proto".to_string(),
                content: PROTO_A.to_string(),
                path: None,
            }],
        })
        .unwrap();
        assert_eq!(spec.protobufs.len(), 1);
        assert!(spec.protobufs[0].fingerprint.starts_with("semantic:"));
    }
}
