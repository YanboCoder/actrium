use super::*;
#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
use actr_config::WasiDataAccess::{self, ReadOnly, ReadWrite};
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
#[cfg(feature = "dynclib-engine")]
use std::sync::{Arc, Barrier};
use tempfile::TempDir;

#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
pub(crate) async fn attach_wasi_fixture(
    root: &TempDir,
    deployment: Option<(PathBuf, WasiDataAccess)>,
    grant: WasiDataDir,
    requested: Option<WasiDataAccess>,
) -> HyperResult<Node<Attached>> {
    use actr_pack::{ActrPackOptions, ActrPackageManifest};
    use std::collections::BTreeMap;

    let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let mut manifest = ActrPackageManifest::from_toml(include_str!(
        "../../actr-pack/tests/fixtures/registration-v2.toml"
    ))
    .unwrap();
    if let Some(access) = requested {
        let capability = match access {
            ReadOnly => package_runtime::WASI_DATA_READ_ONLY,
            ReadWrite => package_runtime::WASI_DATA_READ_WRITE,
        };
        manifest.host.required_capabilities.push(capability.into());
    }
    let package = WorkloadPackage::new(
        actr_pack::pack_actr_package(&ActrPackOptions {
            manifest,
            payloads: BTreeMap::from([(
                "workload/echo.wasm".into(),
                include_bytes!(env!("ACTR_WASM_FIXTURE")).to_vec(),
            )]),
            signing_key: key.clone(),
        })
        .unwrap(),
    );
    let trust = StaticTrust::new(key.verifying_key().to_bytes()).unwrap();
    let mut hyper_config = HyperConfig::new(root.path().join("hyper"), Arc::new(trust));
    hyper_config.wasi_data_dir = grant;
    let hyper = Hyper::new(hyper_config).await.unwrap();
    let mut config = linked_runtime_config(root);
    if let Some((path, access)) = deployment {
        config.wasi_data_dir = Some(path);
        config.wasi_data_access = access;
    }
    Node::from_hyper(hyper, config).attach(&package).await
}

#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
#[tokio::test]
async fn metadata_only_contract_does_not_enable_scoped_runtime() {
    use crate::egress::{EgressPermit, EgressPolicy, EgressRequest};
    use crate::workload::InvocationContext;
    use actr_pack::{ActrPackOptions, ActrPackageManifest, PackageFileEntry};
    use std::collections::BTreeMap;

    struct DenyPolicy;
    impl EgressPolicy for DenyPolicy {
        fn authorize(&self, _: EgressRequest<'_>) -> actr_protocol::ActrResult<EgressPermit> {
            panic!("metadata-only package must not authorize egress")
        }
        fn authorize_inbound(
            &self,
            _: &InvocationContext,
            _: &str,
            _: &str,
            _: &str,
        ) -> actr_protocol::ActrResult<()> {
            panic!("metadata-only package must not authorize inbound calls")
        }
    }

    let root = TempDir::new().unwrap();
    let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let mut manifest = ActrPackageManifest::from_toml(include_str!(
        "../../actr-pack/tests/fixtures/registration-v2.toml"
    ))
    .unwrap();
    let privacy = format!(
        "[privacy_contract]\nschema_version = 1\nrelease_id = {:?}\n",
        manifest.actr_type()
    );
    manifest.files.push(PackageFileEntry {
        path: "contracts/privacy.toml".into(),
        role: "contract".into(),
        media_type: "application/toml".into(),
        size: 0,
        sha256: "0".repeat(64),
    });
    let package = WorkloadPackage::new(
        actr_pack::pack_actr_package(&ActrPackOptions {
            manifest,
            payloads: BTreeMap::from([
                (
                    "workload/echo.wasm".into(),
                    include_bytes!(env!("ACTR_WASM_FIXTURE")).to_vec(),
                ),
                ("contracts/privacy.toml".into(), privacy.into_bytes()),
            ]),
            signing_key: key.clone(),
        })
        .unwrap(),
    );
    let trust = StaticTrust::new(key.verifying_key().to_bytes()).unwrap();
    let mut config = HyperConfig::new(root.path().join("hyper"), Arc::new(trust));
    config.egress_policy = Some(Arc::new(DenyPolicy));
    let hyper = Hyper::new(config).await.unwrap();
    let node = Node::from_hyper(hyper, linked_runtime_config(&root))
        .attach(&package)
        .await
        .unwrap();
    let actr = node.attachment.unwrap().node.workload_dispatch;
    assert!(actr.egress_broker().is_none());
    assert!(
        call_wasi_fixture(&actr, "test/echo", b"hello")
            .await
            .is_ok()
    );
    actr.shutdown().await;
}

#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
async fn call_wasi_fixture(
    actr: &crate::executor::ActrHandle,
    route: &str,
    payload: &'static [u8],
) -> actr_protocol::ActrResult<bytes::Bytes> {
    use crate::workload::{HostAbiFn, HostOperationResult, InvocationContext};
    use actr_protocol::{ActrId, Direction, RpcEnvelope};

    let ctx = crate::test_support::runtime_context_with_host_transport(
        ActrId::default(),
        Arc::new(crate::transport::HostTransport::new()),
    );
    let host_abi: HostAbiFn = Arc::new(|_| Box::pin(async { HostOperationResult::Done }));
    actr.dispatch_envelope(
        RpcEnvelope {
            route_key: route.into(),
            request_id: route.into(),
            direction: Some(Direction::Request as i32),
            payload: Some(bytes::Bytes::from_static(payload)),
            ..Default::default()
        },
        ctx,
        InvocationContext {
            self_id: ActrId::default(),
            caller_id: None,
            request_id: route.into(),
        },
        &host_abi,
    )
    .await
}

#[cfg(all(unix, feature = "wasm-engine", actr_wasm_fixture_available))]
#[test]
fn stalled_guest_file_io_does_not_block_mount_free_attach() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::Duration;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let mounted_root = TempDir::new().unwrap();
        let other_root = TempDir::new().unwrap();
        let data = mounted_root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let fifo = data.join("fixture-state");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let mounted = attach_wasi_fixture(
            &mounted_root,
            Some((data.clone(), ReadWrite)),
            WasiDataDir::Inherit,
            Some(ReadWrite),
        )
        .await
        .unwrap();
        let actr = mounted.attachment.unwrap().node.workload_dispatch;
        let request_actr = actr.clone();
        let mut request = tokio::spawn(async move {
            call_wasi_fixture(&request_actr, "test/wasi-data-block", b"").await
        });
        let marker = data.join("ready");
        let ready = tokio::time::timeout(Duration::from_secs(20), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        // Give the guest time to issue the FIFO open after creating the marker.
        let blocked = tokio::time::timeout(Duration::from_millis(200), &mut request)
            .await
            .is_err();
        let timed_out = if blocked {
            match tokio::time::timeout(Duration::from_secs(10), &mut request).await {
                Ok(Ok(Err(actr_protocol::ActrError::TimedOut))) => true,
                Ok(Ok(Err(actr_protocol::ActrError::Internal(message)))) => {
                    message.contains("WASM invocation timed out")
                }
                _ => false,
            }
        } else {
            false
        };
        // Probe the caller's sole blocking worker independently of cold
        // Wasmtime compilation. Compilation time varies on shared runners.
        let compiler_available =
            tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(|| ())).await;
        let attached = tokio::time::timeout(
            Duration::from_secs(60),
            attach_wasi_fixture(&other_root, None, WasiDataDir::Inherit, None),
        )
        .await;
        // Release a started FIFO open, including when the attach timed out.
        let release = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo);
        let release_error = release.err();
        actr.shutdown().await;
        assert!(ready.is_ok(), "the guest did not reach the FIFO open");
        assert!(blocked, "guest file operation did not block");
        assert!(timed_out, "the guest invocation did not time out");
        assert!(
            release_error.is_none(),
            "failed to release the FIFO reader: {release_error:?}"
        );
        assert!(
            matches!(compiler_available, Ok(Ok(()))),
            "guest file I/O occupied the caller's blocking worker"
        );
        let other = attached
            .expect("mount-free attach exceeded its compilation budget")
            .unwrap();
        other
            .attachment
            .unwrap()
            .node
            .workload_dispatch
            .shutdown()
            .await;
    });
}

#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
#[tokio::test]
async fn wasi_data_attach_reads_and_writes_original_directory_after_trap() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("data");
    std::fs::create_dir(&path).unwrap();
    let node = attach_wasi_fixture(
        &root,
        Some((path.clone(), ReadWrite)),
        WasiDataDir::Inherit,
        Some(ReadWrite),
    )
    .await
    .unwrap();
    let actr = node.attachment.unwrap().node.workload_dispatch;
    let writes = call_wasi_fixture(&actr, "test/wasi-data-write", b"before")
        .await
        .unwrap();
    assert_eq!(writes.as_ref(), &1u32.to_le_bytes());
    assert_eq!(
        call_wasi_fixture(&actr, "test/wasi-data-read", b"")
            .await
            .unwrap(),
        &b"before"[..],
    );
    assert_eq!(
        std::fs::read(path.join("fixture-state")).unwrap(),
        b"before"
    );

    #[cfg(unix)]
    let original = {
        let original = root.path().join("original");
        std::fs::rename(&path, &original).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("fixture-state"), b"replacement").unwrap();
        original
    };
    #[cfg(not(unix))]
    let original = path.clone();

    let error = call_wasi_fixture(&actr, "test/wasi-data-trap", b"")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("trapped"), "{error}");
    assert_eq!(
        call_wasi_fixture(&actr, "test/wasi-data-read", b"")
            .await
            .unwrap(),
        &b"before"[..],
    );
    let writes = call_wasi_fixture(&actr, "test/wasi-data-write", b"after")
        .await
        .unwrap();
    assert_eq!(
        writes.as_ref(),
        &1u32.to_le_bytes(),
        "the trap must reset guest memory"
    );
    assert_eq!(
        std::fs::read(original.join("fixture-state")).unwrap(),
        b"after"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read(path.join("fixture-state")).unwrap(),
        b"replacement"
    );
    actr.shutdown().await;
}

#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
#[tokio::test]
async fn wasi_data_attach_respects_absent_and_disabled_grants() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("data");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("fixture-state"), b"host only").unwrap();
    for (runtime_path, grant) in [
        (None, WasiDataDir::Inherit),
        (Some((path.clone(), ReadWrite)), WasiDataDir::Disabled),
    ] {
        let result = attach_wasi_fixture(&dir, runtime_path, grant, Some(ReadWrite)).await;
        assert!(matches!(
            result,
            Err(HyperError::Config(ref message))
                if message.contains(package_runtime::WASI_DATA_READ_WRITE)
        ));
    }
    for runtime_path in [None, Some((path.clone(), ReadWrite))] {
        let node = attach_wasi_fixture(&dir, runtime_path, WasiDataDir::Inherit, None)
            .await
            .unwrap();
        let actr = node.attachment.unwrap().node.workload_dispatch;
        let error = call_wasi_fixture(&actr, "test/wasi-data-read", b"")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("WASI data read failed"),
            "{error}"
        );
        let error = call_wasi_fixture(&actr, "test/wasi-data-write", b"guest")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("WASI data write failed"),
            "{error}"
        );
        assert_eq!(
            std::fs::read(path.join("fixture-state")).unwrap(),
            b"host only"
        );
        actr.shutdown().await;
    }
}

#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
#[tokio::test]
async fn wasi_data_attach_read_only_denies_writes_even_after_rebuild() {
    let root = TempDir::new().unwrap();
    let directory = root.path().join("data");
    std::fs::create_dir(&directory).unwrap();
    let state = directory.join("fixture-state");

    for (deployment, grant) in [
        (Some((directory.clone(), ReadOnly)), WasiDataDir::Inherit),
        (Some((directory.clone(), ReadWrite)), WasiDataDir::Inherit),
        (None, WasiDataDir::ReadOnlyDirectory(directory.clone())),
    ] {
        std::fs::write(&state, b"host contents").unwrap();
        let node = attach_wasi_fixture(&root, deployment, grant, Some(ReadOnly))
            .await
            .unwrap();
        let actr = node.attachment.unwrap().node.workload_dispatch;
        for rebuild in [false, true] {
            if rebuild {
                let error = call_wasi_fixture(&actr, "test/wasi-data-trap", b"")
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("trapped"), "{error}");
            }

            let read = call_wasi_fixture(&actr, "test/wasi-data-read", b"")
                .await
                .unwrap();
            assert_eq!(read.as_ref(), b"host contents");
            let error = call_wasi_fixture(&actr, "test/wasi-data-write", b"guest")
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("WASI data write failed"),
                "{error}"
            );
            assert_eq!(std::fs::read(&state).unwrap(), b"host contents");
        }

        std::fs::remove_file(&state).unwrap();
        let error = call_wasi_fixture(&actr, "test/wasi-data-write", b"guest")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("WASI data write failed"),
            "{error}"
        );
        assert!(!state.exists());
        actr.shutdown().await;
    }
}

#[cfg(all(feature = "wasm-engine", actr_wasm_fixture_available))]
#[tokio::test]
async fn wasi_data_attach_rejects_required_write_with_a_read_only_grant() {
    let root = TempDir::new().unwrap();
    let directory = root.path().join("data");
    std::fs::create_dir(&directory).unwrap();

    for (deployment, grant) in [
        (Some((directory.clone(), ReadOnly)), WasiDataDir::Inherit),
        (
            Some((directory.clone(), ReadOnly)),
            WasiDataDir::Directory(directory.clone()),
        ),
        (None, WasiDataDir::ReadOnlyDirectory(directory)),
    ] {
        let result = attach_wasi_fixture(&root, deployment, grant, Some(ReadWrite)).await;
        assert!(matches!(
            result,
            Err(HyperError::Config(ref message))
                if message.contains(package_runtime::WASI_DATA_READ_WRITE)
                    && message.contains("only read-only")
        ));
    }
}

fn dev_config(dir: &TempDir) -> HyperConfig {
    let signing_key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let pubkey = signing_key.verifying_key().to_bytes();
    HyperConfig::new(
        dir.path(),
        Arc::new(crate::verify::StaticTrust::new(pubkey).unwrap()),
    )
}

#[tokio::test]
async fn init_creates_data_dir_and_instance_id() {
    let dir = TempDir::new().unwrap();
    let sub = dir.path().join("subdir/nested");
    let signing_key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let config = HyperConfig::new(
        &sub,
        Arc::new(crate::verify::StaticTrust::new(signing_key.verifying_key().to_bytes()).unwrap()),
    );

    let hyper = Hyper::new(config).await.unwrap();
    assert!(sub.exists());
    assert!(!hyper.instance_id().is_empty());
}

#[tokio::test]
async fn instance_id_is_stable_across_reinit() {
    let dir = TempDir::new().unwrap();
    let config1 = dev_config(&dir);
    let hyper1 = Hyper::new(config1).await.unwrap();
    let id1 = hyper1.instance_id().to_string();

    let config2 = dev_config(&dir);
    let hyper2 = Hyper::new(config2).await.unwrap();
    let id2 = hyper2.instance_id().to_string();

    assert_eq!(id1, id2, "instance_id should remain stable across restarts");
}

#[tokio::test]
async fn verify_package_rejects_non_wasm() {
    let dir = TempDir::new().unwrap();
    let hyper = Hyper::new(dev_config(&dir)).await.unwrap();
    let result = hyper
        .verify_package(&WorkloadPackage::new(b"not a wasm file".to_vec()))
        .await;
    assert!(matches!(result, Err(HyperError::InvalidManifest(_))));
}

#[tokio::test]
async fn verify_package_rejects_non_actr_format() {
    let dir = TempDir::new().unwrap();
    let hyper = Hyper::new(dev_config(&dir)).await.unwrap();

    // Non-.actr bytes should return InvalidManifest
    let result = hyper
        .verify_package(&WorkloadPackage::new(b"\0asm\x01\x00\x00\x00".to_vec()))
        .await;
    assert!(matches!(result, Err(HyperError::InvalidManifest(_))));
}

/// A custom [`crate::verify::TrustProvider`] that returns a fixed
/// [`VerifiedRuntimePackage`] without doing real verification — used to prove Hyper
/// re-validates the identity at the trust boundary regardless of the provider.
#[derive(Debug)]
struct FakeTrust {
    verified: VerifiedRuntimePackage,
}

#[async_trait::async_trait]
impl crate::verify::TrustProvider for FakeTrust {
    async fn verify_package(&self, _bytes: &[u8]) -> HyperResult<VerifiedRuntimePackage> {
        Ok(self.verified.clone())
    }
}

#[tokio::test]
async fn verify_package_rejects_invalid_identity_from_custom_provider() {
    let dir = TempDir::new().unwrap();
    let mut bad = fake_manifest();
    // A signed-but-malicious identity: traversal attempt in the version field.
    let RuntimePackageManifest::V2(manifest) = &mut bad.manifest;
    manifest.actr.version = "../../victim".into();
    let config = HyperConfig::new(dir.path(), Arc::new(FakeTrust { verified: bad }));
    let hyper = Hyper::new(config).await.unwrap();
    let result = hyper
        .verify_package(&WorkloadPackage::new(b"anything".to_vec()))
        .await;
    assert!(
        matches!(result, Err(HyperError::InvalidManifest(_))),
        "expected InvalidManifest for unsafe identity, got: {:?}",
        result.err()
    );
}

// ─── Issuer integration tests (mockito mock server) ────────────────────────

/// Signed manifest shape for tests where the mock does not inspect signature bytes.
fn fake_manifest() -> VerifiedRuntimePackage {
    let mut manifest = actr_pack::ActrPackageManifest::from_toml(include_str!(
        "../../actr-pack/tests/fixtures/registration-v2.toml"
    ))
    .unwrap();
    manifest.actr.publisher = "test-publisher".into();
    manifest.actr.name = "TestActr".into();
    manifest.actr.version = "0.1.0".into();
    VerifiedPackage {
        manifest: RuntimePackageManifest::V2(Box::new(manifest)),
        manifest_raw: vec![],
        sig_raw: vec![0u8; 64],
        signing_public_key: [0u8; 32],
    }
}

/// Helper: build valid RegisterResponse protobuf bytes with credential data.
fn fake_register_response_bytes() -> Vec<u8> {
    use actr_protocol::{
        AIdCredential, ActrId, ActrType, IdentityClaims, RegisterResponse, TurnCredential,
        register_response,
    };

    let claims = IdentityClaims {
        realm: "test@example.com".to_string(),
        actr_id: "test-actr-id".to_string(),
        expires_at: u64::MAX,
        protocol_version: 1,
        issuer: "test@example.com".to_string(),
        provider: "provider.example".to_string(),
        audience: "actr.signaling".to_string(),
        actr_type: ActrType::default(),
        member: "member-1".to_string(),
        client_key: "0000000000000000".to_string(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: None,
        actr_public_key: None,
    };
    let claims_bytes = claims.encode_to_vec();

    let credential = AIdCredential {
        key_id: 1,
        claims: claims_bytes.into(),
        signature: vec![0u8; 64].into(),
    };

    let actr_id = ActrId {
        realm: "test@example.com".to_string(),
        serial_number: 42,
    };

    let turn = TurnCredential {
        protocol_version: 1,
        realm: "test@example.com".to_string(),
        provider: "provider.example".to_string(),
        audience: "actr.turn".to_string(),
        username: "user".to_string(),
        password: "pass".to_string(),
        expires_at: u64::MAX,
    };

    let ok = register_response::RegisterOk {
        actr_id,
        credential,
        turn_credential: turn,
        credential_expires_at: None,
        signaling_heartbeat_interval_secs: 30,
        signing_pubkey: vec![0u8; 32].into(),
        signing_key_id: 1,
        renewal_token: None,
        renewal_token_expires_at: None,
    };

    RegisterResponse {
        result: Some(register_response::Result::Success(ok)),
    }
    .encode_to_vec()
}

fn test_service_spec() -> Option<ServiceSpec> {
    Some(ServiceSpec {
        name: "EchoService".to_string(),
        description: Some("test service".to_string()),
        fingerprint: "fp-123".to_string(),
        protobufs: vec![],
        published_at: None,
        tags: vec!["latest".to_string()],
    })
}

fn test_acl() -> Option<Acl> {
    Some(Acl { rules: vec![] })
}

fn linked_runtime_config(dir: &TempDir) -> actr_config::RuntimeConfig {
    actr_config::RuntimeConfig {
        package: actr_config::PackageInfo {
            name: "LinkedActr".to_string(),
            actr_type: actr_protocol::ActrType {
                publisher: "test-publisher".to_string(),
                name: "LinkedActr".to_string(),
                version: "0.1.0".to_string(),
            },
            description: None,
            authors: vec![],
            license: None,
        },
        signaling_url: url::Url::parse("ws://localhost:8081/signaling/ws").unwrap(),
        realm: "test7@example.com".to_string(),
        issuer_endpoint: "http://localhost:8081/issuer".to_string(),
        realm_client_key: None,
        visible_in_discovery: true,
        acl: test_acl(),
        mailbox_path: None,
        scripts: std::collections::HashMap::new(),
        webrtc: actr_config::WebRtcConfig::default(),
        observability: actr_config::ObservabilityConfig {
            filter_level: "info".to_string(),
            tracing_enabled: false,
            tracing_endpoint: "http://localhost:4317".to_string(),
            tracing_service_name: "linked-test".to_string(),
            logs_enabled: false,
            ca_cert_path: None,
        },
        config_dir: dir.path().to_path_buf(),
        trust: vec![],
        package_path: None,
        web: None,
        storage_root: None,
        wasi_data_dir: None,
        wasi_data_access: actr_config::WasiDataAccess::default(),
        oci: None,
        actrium: None,
    }
}

#[test]
fn linked_register_request_uses_linked_auth_mode() {
    let dir = TempDir::new().unwrap();
    let signer = SigningKey::from_bytes(&[9; 32]);
    let req =
        build_linked_register_request(&linked_runtime_config(&dir), test_service_spec(), &signer)
            .unwrap();

    assert_eq!(req.auth_mode, Some(RegisterAuthMode::Linked as i32));
    assert_eq!(req.manifest_raw, None);
    assert_eq!(req.publisher_signature, None);
    assert!(req.ws_address.is_none());
}

struct RegistrationTestWorkload;

#[async_trait::async_trait]
impl crate::workload::LinkedWorkloadHandle for RegistrationTestWorkload {}

async fn registration_test_node(dir: &TempDir, package: bool) -> Node<Attached> {
    let hyper = Hyper::new(dev_config(dir)).await.unwrap();
    let mut node = Node::from_hyper(hyper, linked_runtime_config(dir))
        .link_handle(Arc::new(RegistrationTestWorkload))
        .await
        .unwrap();
    if package {
        node.attachment.as_mut().unwrap().verified = Some(fake_manifest());
    }
    node
}

#[tokio::test]
async fn registration_preserves_the_sent_request_for_credential_recovery() {
    use crate::lifecycle::credential_manager::RegistrationContext;

    for package in [false, true] {
        let spec = if package { None } else { test_service_spec() };
        let mut server = mockito::Server::new_async().await;
        let received = Arc::new(std::sync::Mutex::new(None));
        let captured = received.clone();
        let mock = server
            .mock("POST", "/register")
            .match_request(move |request| {
                let request = RegisterRequest::decode(request.body().unwrap().as_slice()).unwrap();
                *captured.lock().unwrap() = Some(request);
                true
            })
            .with_status(200)
            .with_header("content-type", "application/x-protobuf")
            .with_body(fake_register_response_bytes())
            .expect(1)
            .create_async()
            .await;
        let dir = TempDir::new().unwrap();
        let registered = registration_test_node(&dir, package)
            .await
            .register_with(&server.url(), spec.clone())
            .await
            .unwrap();
        mock.assert_async().await;

        let node = registered.attachment.unwrap().node;
        assert!(node.preregistered_credential.is_some());
        let context = node.preregistered_registration_context.unwrap();
        let saved = match (package, context) {
            (true, RegistrationContext::Package { request, .. })
            | (false, RegistrationContext::Linked { request, .. }) => request,
            _ => panic!("credential recovery changed the workload's registration mode"),
        };
        assert_eq!(saved, received.lock().unwrap().take().unwrap());
        assert_eq!(saved.realm, "test7@example.com");
        assert_eq!(saved.service_spec, spec);
        assert_eq!(saved.acl, test_acl());
        if package {
            assert_eq!(saved.publisher_signature, Some(vec![0; 64].into()));
            assert_eq!(saved.signing_public_key, Some(vec![0; 32].into()));
        } else {
            assert!(saved.ws_address.is_none());
        }
    }
}

#[cfg(feature = "test-utils")]
#[tokio::test]
async fn preregistered_credentials_keep_the_workload_recovery_context() {
    use crate::lifecycle::credential_manager::RegistrationContext;
    use actr_protocol::{RegisterResponse, register_response};

    for package in [false, true] {
        let dir = TempDir::new().unwrap();
        let response = RegisterResponse::decode(fake_register_response_bytes().as_slice()).unwrap();
        let Some(register_response::Result::Success(ok)) = response.result else {
            panic!("fixture must contain a successful registration");
        };
        let registered = registration_test_node(&dir, package)
            .await
            .try_with_preregistered_credential(ok.clone())
            .unwrap();
        let node = registered.attachment.unwrap().node;
        assert_eq!(node.preregistered_credential, Some(ok));
        match (package, node.preregistered_registration_context.unwrap()) {
            (true, RegistrationContext::Package { request, .. }) => {
                assert_eq!(request.realm, "test7@example.com");
                assert_eq!(request.auth_mode, Some(RegisterAuthMode::Package as i32));
                assert_eq!(request.publisher_signature, Some(vec![0; 64].into()));
                assert_eq!(request.signing_public_key, Some(vec![0; 32].into()));
            }
            (false, RegistrationContext::Linked { request, .. }) => {
                assert_eq!(request.auth_mode, Some(RegisterAuthMode::Linked as i32));
                assert_eq!(request.acl, test_acl());
            }
            _ => panic!("pre-registration must preserve the workload's auth mode"),
        }
    }
}

/// Exercise the actual Host request/context builder with public material from
/// the same v2 packer/verifier and fixture consumed by the real Issuer tests.
#[tokio::test]
async fn v2_registration_preserves_original_material_for_credential_recovery() {
    use crate::lifecycle::credential_manager::RegistrationContext;
    use actr_pack::{ActrPackOptions, ActrPackageManifest};
    use std::collections::BTreeMap;

    let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let source = include_str!("../../actr-pack/tests/fixtures/registration-v2.toml");
    let package = actr_pack::pack_actr_package(&ActrPackOptions {
        manifest: ActrPackageManifest::from_toml(source).unwrap(),
        payloads: BTreeMap::from([("workload/echo.wasm".into(), b"\0asm\x0d\0\x01\0".to_vec())]),
        signing_key: key.clone(),
    })
    .unwrap();
    let verified = actr_pack::verify_runtime_package_bounded(
        &package,
        &key.verifying_key(),
        actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
    )
    .unwrap();
    let mut server = mockito::Server::new_async().await;
    let received = Arc::new(std::sync::Mutex::new(None));
    let captured = received.clone();
    let mock = server
        .mock("POST", "/register")
        .match_request(move |request| {
            let request = RegisterRequest::decode(request.body().unwrap().as_slice()).unwrap();
            *captured.lock().unwrap() = Some(request);
            true
        })
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(fake_register_response_bytes())
        .expect(1)
        .create_async()
        .await;
    let dir = TempDir::new().unwrap();
    let mut attached = registration_test_node(&dir, false).await;
    attached.attachment.as_mut().unwrap().verified = Some(verified.clone());
    let registered = attached.register(&server.url()).await.unwrap();
    mock.assert_async().await;
    let node = registered.attachment.unwrap().node;
    let Some(RegistrationContext::Package { request: saved, .. }) =
        node.preregistered_registration_context
    else {
        panic!("v2 package must retain package-mode recovery context");
    };
    assert_eq!(saved, received.lock().unwrap().take().unwrap());
    assert_eq!(saved.actr_type, verified.manifest.actr_type());
    assert_eq!(
        saved.manifest_raw.as_deref(),
        Some(verified.manifest_raw.as_slice())
    );
    assert_eq!(
        saved.publisher_signature.as_deref(),
        Some(verified.sig_raw.as_slice())
    );
    assert_eq!(
        saved.signing_public_key.as_deref(),
        Some(key.verifying_key().as_bytes().as_slice())
    );
    assert_eq!(saved.target, None);
    assert_eq!(saved.auth_mode, Some(RegisterAuthMode::Package as i32));
}

#[tokio::test]
async fn with_actr_type_overrides_pending_runtime_metadata() {
    let dir = TempDir::new().unwrap();
    let hyper = Hyper::new(dev_config(&dir)).await.unwrap();
    let node = Node::from_hyper(hyper, linked_runtime_config(&dir)).with_actr_type(
        actr_protocol::ActrType {
            publisher: "acme".into(),
            name: "UnifiedActr".into(),
            version: "1.0.0".into(),
        },
    );

    let actr_type = node.runtime_config().actr_type();
    assert_eq!(actr_type.publisher, "acme");
    assert_eq!(actr_type.name, "UnifiedActr");
    assert_eq!(actr_type.version, "1.0.0");
}

#[tokio::test]
async fn linked_manifest_identity_rejects_actr_type_override() {
    let dir = TempDir::new().unwrap();
    let hyper = Hyper::new(dev_config(&dir)).await.unwrap();
    let manifest_type = actr_protocol::ActrType {
        publisher: "acme".into(),
        name: "ManifestActr".into(),
        version: "1.0.0".into(),
    };
    let manifest = actr_config::ManifestConfig {
        package: actr_config::PackageInfo {
            name: manifest_type.name.clone(),
            actr_type: manifest_type.clone(),
            description: None,
            authors: vec![],
            license: None,
        },
        exports: vec![],
        dependencies: vec![],
        acl: None,
        tags: vec![],
        scripts: std::collections::HashMap::new(),
        binary: None,
        build: None,
        config_dir: dir.path().to_path_buf(),
    };
    let requested_type = actr_protocol::ActrType {
        publisher: "other".into(),
        name: "Override".into(),
        version: "9.9.9".into(),
    };

    let node = Node::from_hyper(hyper, linked_runtime_config(&dir))
        .with_linked_manifest(manifest)
        .with_actr_type(requested_type);

    assert_eq!(node.runtime_config().actr_type(), &manifest_type);
}

#[cfg(feature = "dynclib-engine")]
#[test]
fn dynclib_cache_path_uses_hash_and_platform_suffix() {
    let dir = TempDir::new().unwrap();
    let path = v2_dynclib_cache_path(dir.path(), &[0xAB; 32]);

    assert_eq!(
        path.parent().unwrap(),
        dynclib_cache_dir(dir.path()).join("v2")
    );
    assert_eq!(
        path.file_name().unwrap().to_string_lossy(),
        format!("{}{}", hex::encode([0xAB; 32]), dynclib_tempfile_suffix())
    );
}

#[cfg(feature = "dynclib-engine")]
#[test]
fn v2_dynclib_cache_replaces_corrupted_bytes() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cached.so");
    std::fs::write(&path, b"invalid data").unwrap();
    ensure_v2_dynclib_cache_file(&path, b"signed bytes").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"signed bytes");
    ensure_v2_dynclib_cache_file(&path, b"signed bytes").unwrap();
}

#[cfg(feature = "dynclib-engine")]
#[test]
fn v2_dynclib_cache_stays_openable_during_concurrent_repairs() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cached.so");
    let binary = vec![0x5a; 4 * 1024 * 1024];
    std::fs::write(&path, b"invalid data").unwrap();

    let start = Barrier::new(5);
    std::thread::scope(|scope| {
        let repairs: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    ensure_v2_dynclib_cache_file(&path, &binary).unwrap();
                    assert!(v2_dynclib_cache_matches(&path, &binary));
                })
            })
            .collect();

        start.wait();
        loop {
            std::fs::File::open(&path).expect("the cache path must remain openable during repair");
            if repairs.iter().all(|repair| repair.is_finished()) {
                break;
            }
            std::thread::yield_now();
        }
    });
}

#[cfg(all(feature = "dynclib-engine", unix))]
#[test]
fn v2_dynclib_cache_does_not_follow_a_symlink() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("target");
    let path = dir.path().join("cached.so");
    std::fs::write(&target, b"signed bytes").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    ensure_v2_dynclib_cache_file(&path, b"signed bytes").unwrap();
    assert!(!std::fs::symlink_metadata(&path).unwrap().is_symlink());
    assert_eq!(std::fs::read(&target).unwrap(), b"signed bytes");
}

fn fake_v2_native_package(
    key: &SigningKey,
    configure: impl FnOnce(&mut actr_pack::ActrPackageManifest),
) -> WorkloadPackage {
    use actr_pack::{ActrPackOptions, ActrPackageManifest};
    use std::collections::BTreeMap;

    let mut manifest = ActrPackageManifest::from_toml(include_str!(
        "../../actr-pack/tests/fixtures/registration-v2.toml"
    ))
    .unwrap();
    manifest.workload.profile = "actr.native/1".into();
    manifest.workload.entry = "bin/test.so".into();
    manifest.files[0].path = manifest.workload.entry.clone();
    manifest.files[0].media_type = "application/octet-stream".into();
    configure(&mut manifest);
    WorkloadPackage::new(
        actr_pack::pack_actr_package(&ActrPackOptions {
            manifest,
            payloads: BTreeMap::from([("bin/test.so".into(), b"not a library".to_vec())]),
            signing_key: key.clone(),
        })
        .unwrap(),
    )
}

#[tokio::test]
async fn v2_native_package_loading_is_gated_by_dynclib_engine() {
    let dir = TempDir::new().unwrap();
    let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let package = fake_v2_native_package(&key, |_| {});
    let trust = StaticTrust::new(key.verifying_key().to_bytes()).unwrap();
    let config = HyperConfig::new(dir.path().join("hyper"), Arc::new(trust));
    let hyper = Hyper::new(config).await.unwrap();
    let error = match Node::from_hyper(hyper, linked_runtime_config(&dir))
        .attach(&package)
        .await
    {
        Ok(_) => panic!("a non-library must not load"),
        Err(error) => error.to_string(),
    };
    let expected = if cfg!(feature = "dynclib-engine") {
        "failed to load native package"
    } else {
        "native package requires the `dynclib-engine` feature"
    };
    assert!(error.contains(expected), "unexpected error: {error}");
}

#[tokio::test]
async fn v2_native_package_rejects_untrusted_signature_before_loading() {
    let dir = TempDir::new().unwrap();
    let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let other_key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
    let package = fake_v2_native_package(&other_key, |_| {});
    let trust = StaticTrust::new(key.verifying_key().to_bytes()).unwrap();
    let config = HyperConfig::new(dir.path(), Arc::new(trust));
    let hyper = Hyper::new(config).await.unwrap();
    let error = hyper.load_workload_package(&package).await.err().unwrap();
    assert!(
        matches!(error, HyperError::SignatureVerificationFailed(_)),
        "unexpected error: {error}"
    );
    assert!(!dir.path().join("dynclib-cache").exists());
}

#[tokio::test]
async fn v2_native_package_rejects_unsupported_host_requirements_before_loading() {
    for (api, required, optional, expected) in [
        (
            ">=2.0.0",
            None,
            None,
            "native host API 1.0.0 does not satisfy",
        ),
        (
            "^1.0.0",
            Some("wasi.data.read-write"),
            None,
            "actr.native/1 does not support host capabilities",
        ),
        (
            "^1.0.0",
            None,
            Some("wasi.data.read-only"),
            "actr.native/1 does not support host capabilities",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
        let package = fake_v2_native_package(&key, |manifest| {
            manifest.host.api = api.into();
            manifest.host.required_capabilities = required.into_iter().map(String::from).collect();
            manifest.host.optional_capabilities = optional.into_iter().map(String::from).collect();
        });
        let trust = StaticTrust::new(key.verifying_key().to_bytes()).unwrap();
        let config = HyperConfig::new(dir.path(), Arc::new(trust));
        let hyper = Hyper::new(config).await.unwrap();
        let error = hyper.load_workload_package(&package).await.err().unwrap();
        assert!(
            matches!(error, HyperError::InvalidManifest(_)) && error.to_string().contains(expected),
            "unexpected error: {error}"
        );
        assert!(!dir.path().join("dynclib-cache").exists());
    }
}

/// Package bootstrap always authenticates with the publisher manifest and does
/// not read or write legacy PSK keys.
#[tokio::test]
async fn bootstrap_package_uses_manifest_auth() {
    let response_body = fake_register_response_bytes();

    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", "/register")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(response_body)
        .expect(1)
        .create_async()
        .await;

    let dir = TempDir::new().unwrap();
    let config = dev_config(&dir);
    let hyper = Hyper::new(config).await.unwrap();

    let manifest = fake_manifest();
    let result = hyper
        .bootstrap_credential(
            &manifest,
            &server.url(),
            "test@example.com",
            test_service_spec(),
            test_acl(),
            None,
        )
        .await;

    mock.assert_async().await;
    assert!(
        result.is_ok(),
        "Package registration should succeed, got: {:?}",
        result.err()
    );

    // Verify no legacy PSK keys are written to ActrStore.
    let namespace = storage_namespace_for(&manifest.manifest).unwrap();
    let root = SecureStorageRoot::new(hyper.config().storage_root())
        .await
        .unwrap();
    let store = ActrStore::open_under(&root, &namespace).await.unwrap();
    assert!(
        store.kv_get("hyper:psk:token").await.unwrap().is_none(),
        "PSK token must not be stored after PSK removal"
    );
}

/// Issuer errors should propagate as HyperError::IssuerBootstrapFailed.
#[tokio::test]
async fn bootstrap_issuer_error_propagates() {
    use actr_protocol::{ErrorResponse, RegisterResponse, register_response};

    let error_resp = RegisterResponse {
        result: Some(register_response::Result::Error(ErrorResponse {
            code: 403,
            message: "publisher not trusted".to_string(),
        })),
    }
    .encode_to_vec();

    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("POST", "/register")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(error_resp)
        .create_async()
        .await;

    let dir = TempDir::new().unwrap();
    let config = dev_config(&dir);
    let hyper = Hyper::new(config).await.unwrap();

    let manifest = fake_manifest();
    let result = hyper
        .bootstrap_credential(
            &manifest,
            &server.url(),
            "test@example.com",
            test_service_spec(),
            test_acl(),
            None,
        )
        .await;

    assert!(
        matches!(result, Err(HyperError::IssuerBootstrapFailed(_))),
        "Issuer errors should propagate as IssuerBootstrapFailed, got: {:?}",
        result
    );
}

/// A rejected Issuer registration must not create the per-actr database
/// (issue #350 acceptance; repeated rejected identities must not accumulate
/// empty databases). The store is opened only after a successful response.
#[tokio::test]
async fn bootstrap_issuer_rejection_creates_no_database() {
    use actr_protocol::{ErrorResponse, RegisterResponse, register_response};

    let error_resp = RegisterResponse {
        result: Some(register_response::Result::Error(ErrorResponse {
            code: 403,
            message: "publisher not trusted".to_string(),
        })),
    }
    .encode_to_vec();

    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("POST", "/register")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(error_resp)
        .create_async()
        .await;

    let dir = TempDir::new().unwrap();
    let config = dev_config(&dir);
    let hyper = Hyper::new(config).await.unwrap();

    let manifest = fake_manifest();
    let result = hyper
        .bootstrap_credential(
            &manifest,
            &server.url(),
            "test@example.com",
            test_service_spec(),
            test_acl(),
            None,
        )
        .await;
    assert!(matches!(result, Err(HyperError::IssuerBootstrapFailed(_))));

    // The would-be database path must not exist after a rejected registration.
    let namespace = storage_namespace_for(&manifest.manifest).unwrap();
    let root = SecureStorageRoot::new(hyper.config().storage_root())
        .await
        .unwrap();
    let db_path = root.path_for(&namespace).unwrap();
    assert!(
        !db_path.exists(),
        "rejected registration must not create a database at {}",
        db_path.display()
    );
}

// ── pure helper functions ───────────────────────────────────────────────

use actr_protocol::{ActrType, RegisterAuthMode};

#[test]
fn linked_registration_does_not_advertise_a_peer_websocket_endpoint() {
    let dir = TempDir::new().unwrap();
    let cfg = linked_runtime_config(&dir);
    let signer = SigningKey::from_bytes(&[9; 32]);
    let req = build_linked_register_request(&cfg, None, &signer).unwrap();
    assert_eq!(req.actr_type, cfg.actr_type().clone());
    assert_eq!(req.realm, cfg.realm);
    assert_eq!(req.auth_mode, Some(RegisterAuthMode::Linked as i32));
    assert!(req.ws_address.is_none());
}

#[test]
fn linked_dependency_metadata_loads_from_explicit_manifest_and_ignores_lock() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("manifest.toml"),
        r#"[package]
name = "LinkedClient"
publisher = "acme"
version = "1.0.0"

[dependencies]
echo = { actr_type = "acme/EchoActr@1.0.0", service = "EchoService:service_semantic:echo" }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("manifest.lock.toml"),
        "[metadata]\nversion = 1\ngenerated_at = \"2026-08-06T00:00:00Z\"\n",
    )
    .unwrap();

    let manifest =
        actr_config::ConfigParser::from_manifest_file(dir.path().join("manifest.toml")).unwrap();
    let metadata = resolve_linked_dependency_metadata(&manifest).unwrap();
    assert_eq!(
        metadata
            .aliases
            .get("echo")
            .map(ActrType::to_string_repr)
            .as_deref(),
        Some("acme/EchoActr@1.0.0")
    );
    assert_eq!(
        metadata.fingerprints.values().next().map(String::as_str),
        Some("service_semantic:echo")
    );

    let mut duplicate_alias_manifest = manifest.clone();
    let mut duplicate = duplicate_alias_manifest.dependencies[0].clone();
    duplicate.actr_type = Some(ActrType {
        publisher: "acme".into(),
        name: "OtherEchoActr".into(),
        version: "1.0.0".into(),
    });
    duplicate_alias_manifest.dependencies.push(duplicate);
    let error = resolve_linked_dependency_metadata(&duplicate_alias_manifest)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("alias `echo` is declared more than once"),
        "{error}"
    );

    std::fs::write(
        dir.path().join("manifest.toml"),
        r#"[package]
name = "LinkedClient"
publisher = "acme"
version = "1.0.0"

[dependencies]
echo = {}
"#,
    )
    .unwrap();
    let manifest =
        actr_config::ConfigParser::from_manifest_file(dir.path().join("manifest.toml")).unwrap();
    let error = resolve_linked_dependency_metadata(&manifest)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("must declare a complete actr_type"),
        "{error}"
    );

    std::fs::write(
        dir.path().join("manifest.toml"),
        r#"[package]
name = "LinkedClient"
publisher = "acme"
version = "1.0.0"

[dependencies]
echo = { actr_type = "acme/EchoActr@1.0.0" }
echo_copy = { actr_type = "acme/EchoActr@1.0.0" }
"#,
    )
    .unwrap();
    let manifest =
        actr_config::ConfigParser::from_manifest_file(dir.path().join("manifest.toml")).unwrap();
    let error = resolve_linked_dependency_metadata(&manifest)
        .unwrap_err()
        .to_string();
    assert!(error.contains("more than one dependency alias"), "{error}");
}
