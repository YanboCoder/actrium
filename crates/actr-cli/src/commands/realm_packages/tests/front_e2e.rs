use super::*;
use crate::commands::realm_members::{KeyArgs, Member};
use actr_hyper::{ActrRef, Node, WorkloadPackage};
use actr_protocol::realm_membership::{MembershipOp, MembershipRequest};
use actr_protocol::realm_profile::{FrontUpdate, LocalRealmFront};
use actr_protocol::{ActrId, PayloadType, RpcRequest};
use prost::Message;

mod documents {
    #![allow(dead_code)]
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/e2e/actr/package-runtime-echo/fixtures/documents.rs"
    ));
}

#[derive(Message)]
struct EchoRequest {
    #[prost(string, tag = "1")]
    message: String,
}

#[derive(Message)]
struct EchoResponse {
    #[prost(string, tag = "1")]
    reply: String,
    #[prost(uint64, tag = "2")]
    timestamp: u64,
}

impl RpcRequest for EchoRequest {
    type Response = EchoResponse;

    fn route_key() -> &'static str {
        "echo.EchoService.Echo"
    }

    fn payload_type() -> PayloadType {
        PayloadType::RpcReliable
    }
}

#[derive(Deserialize)]
struct Request {
    owner_key: PathBuf,
    front_key: PathBuf,
    selection: PathBuf,
    output: PathBuf,
    public_profile_url: String,
    issuer_profile_url: String,
    issuer_ca: PathBuf,
    package_key: String,
    service_actrs: Option<[String; 2]>,
}

#[tokio::test]
#[ignore = "invoked by the package-runtime-echo Loran verifier"]
async fn realm_package_verifier_fixture() -> Result<()> {
    let path = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .with_context(|| format!("{name} is missing"))
    };
    let output = path("ACTR_REALM_E2E_VERIFY_OUTPUT")?;
    let args = CheckArgs {
        selection: path("ACTR_REALM_E2E_VERIFY_SELECTION")?,
        output: output.clone(),
        trust_dir: Some(path("ACTR_REALM_E2E_VERIFY_TRUST")?),
        local_front: None,
        probe_realm: None,
        probe: ServiceProbeArgs::default(),
    };
    let verified = check_selection_with(&args, |url, limit| async move {
        documents::fetch_https(&url, limit).await
    })
    .await?;
    std::fs::write(output.join("report.json"), serde_json::to_vec(&verified)?)?;
    Ok(())
}

/// Exercise the release CLI and native Front before publication and after
/// both release and rollback against the live Service Actrs.
#[tokio::test]
#[ignore = "started by package-runtime-echo/lib/realm-scenarios.sh"]
async fn realm_front_release_fixture() -> Result<()> {
    let request: Request =
        serde_json::from_slice(&std::fs::read(std::env::var("ACTR_REALM_E2E_REQUEST")?)?)?;
    let owner = Member::load(&KeyArgs {
        key: request.owner_key,
    })?;
    let realm = &owner.file.realm;
    let provider = &owner.file.provider_id;
    let direct = reqwest::Client::builder()
        .https_only(true)
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_pem(&std::fs::read(
            request.issuer_ca,
        )?)?)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    let get = |url: String, limit| {
        let direct = &direct;
        let public_url = &request.public_profile_url;
        let issuer_url = &request.issuer_profile_url;
        async move {
            if &url == public_url {
                let bytes = direct
                    .get(issuer_url)
                    .send()
                    .await?
                    .error_for_status()?
                    .bytes()
                    .await?;
                ensure!(bytes.len() <= limit, "Profile body exceeds limit");
                Ok(bytes.to_vec())
            } else {
                documents::fetch_https(&url, limit).await
            }
        }
    };
    let args = FetchArgs {
        realm: realm.clone(),
        additional: vec![],
        output: request.output.clone(),
    };
    // Start the joint Service switch from an already accepted Local Front.
    let local_archive = if request.service_actrs.is_some() {
        let pair = fetch_with(&args, &get).await?;
        let archive = std::fs::read(pair["front"].as_str().context("verified Front path")?)?;
        let (profile, _, _) =
            resolve_profile(realm, None, |url| get(url, DOCUMENT_LIMIT), None).await?;
        let mut selection = profile.selection.context("active selection")?;
        let front = selection
            .packages
            .get_mut(&selection.front_package)
            .context("selected Front")?;
        front.href = "echo-front.actr".into();
        front
            .dependencies
            .insert("service".into(), selection.primary_package.clone());
        front.local_path = Some(LocalRealmFront {
            signing_key_id: actr_protocol::package_key_id(&base64::Engine::decode(
                &STANDARD,
                &request.package_key,
            )?),
            allow_rebuild: false,
        });
        front::release_with(
            realm,
            provider,
            &request.output,
            Some(selection),
            &get,
            |operation| owner.send_with_outcome(operation),
        )
        .await?;
        Some(archive)
    } else {
        None
    };
    let mut previous = None;
    let mut original = None;
    let mut original_selection: Option<RealmPackageSelection> = None;
    for step in 0..3 {
        if step > 0 {
            let selection = (step == 1)
                .then(|| crate::commands::realm::read_selection(&request.selection))
                .transpose()?;
            if step == 1 && request.service_actrs.is_some() {
                let (baseline, _, _) =
                    resolve_profile(realm, None, |url| get(url, DOCUMENT_LIMIT), None).await?;
                let mut incompatible = selection.clone().context("target selection")?;
                let (_, previous_front) = original_selection
                    .as_ref()
                    .context("previous selection")?
                    .selected()
                    .map_err(anyhow::Error::msg)?;
                incompatible
                    .packages
                    .insert(incompatible.front_package.clone(), previous_front.clone());
                let mismatch = front::release_with(
                    realm,
                    provider,
                    &request.output,
                    Some(incompatible.clone()),
                    &get,
                    |_| async { panic!("incompatible package selection attempted publication") },
                )
                .await
                .unwrap_err();
                ensure!(
                    mismatch
                        .to_string()
                        .contains("Choose a different Front package or version too."),
                    "unexpected Service identity check failure: {mismatch:#}"
                );
                let mut request = MembershipRequest::new(
                    MembershipOp::SwitchService,
                    realm,
                    provider,
                    &hex::encode(rand::random::<[u8; 16]>()),
                );
                request.selection = Some(incompatible);
                request.service_update = Some(FrontUpdate {
                    operation_id: hex::encode(rand::random::<[u8; 16]>()),
                    expected_sequence: baseline.sequence,
                    rollback: false,
                });
                match owner.send_with_outcome(request).await {
                    Err(SendError::Refused(error))
                        if error
                            .to_string()
                            .contains("Choose a different Front package or version too.") => {}
                    Err(error) => return Err(error.into()),
                    Ok(_) => bail!("Issuer accepted a Service-only program change"),
                }
                let (unchanged, _, _) =
                    resolve_profile(realm, None, |url| get(url, DOCUMENT_LIMIT), None).await?;
                ensure!(
                    unchanged.sequence == baseline.sequence,
                    "incompatible package selection changed the Profile"
                );
                println!(
                    "SERVICE_PACKAGE_GATE sequence={} rejected_service_only_switch",
                    baseline.sequence
                );
            }

            front::release_with(
                realm,
                provider,
                &request.output,
                selection,
                &get,
                |operation| owner.send_with_outcome(operation),
            )
            .await?;
        }
        let pair = fetch_with(&args, &get).await?;
        let (profile, _, _) =
            resolve_profile(realm, None, |url| get(url, DOCUMENT_LIMIT), None).await?;
        let selection = profile.selection.as_ref().context("active selection")?;
        let (service, front) = selection.selected().map_err(anyhow::Error::msg)?;
        let front_archive = if front.local_path.is_some() {
            let archive = local_archive
                .clone()
                .context("fixture's local Front archive")?;
            ensure!(
                hex::encode(Sha256::digest(&archive)) == front.sha256,
                "restored Local Front digest differs from the fixture archive"
            );
            archive
        } else {
            std::fs::read(pair["front"].as_str().context("verified Front path")?)?
        };
        let (candidate, service_actr) = call_echo(
            &profile,
            front_archive,
            &request.front_key,
            &request.package_key,
            &request.output.join(format!("runtime-{step}")),
        )
        .await?;
        if let Some(actrs) = &request.service_actrs {
            ensure!(
                front.local_path.is_some() == (step != 1),
                "Service release did not switch away from and restore the Local Front"
            );
            let expected = &actrs[usize::from(step == 1)];
            ensure!(
                service_actr.to_string_repr() == *expected,
                "RPC reached the wrong Service Actr"
            );
            let document: Value = serde_json::from_slice(profile.document())?;
            ensure!(
                document.get("service_actr_id").is_none(),
                "signed Profile pinned an ActrId"
            );
        }
        println!(
            "{} sequence={} front={} front_sha256={} service={} service_sha256={} service_actr={}",
            if request.service_actrs.is_some() {
                "SERVICE_SWITCH"
            } else {
                "FRONT_RELEASE"
            },
            profile.sequence,
            front.r#type,
            front.sha256,
            service.r#type,
            service.sha256,
            service_actr.to_string_repr()
        );
        if let Some((first_sequence, first_service, first_front, first_actr)) = &original {
            ensure!(
                profile.sequence == first_sequence + step,
                "unexpected Profile sequence"
            );
            if request.service_actrs.is_none() || step == 2 {
                ensure!(
                    service == first_service && service_actr == *first_actr,
                    "did not call the original Service"
                );
            } else {
                ensure!(
                    service.r#type != first_service.r#type
                        && service.sha256 != first_service.sha256
                        && service_actr != *first_actr,
                    "candidate Service was not activated"
                );
            }
            if step == 1 {
                ensure!(front != first_front, "Front did not upgrade");
            } else {
                ensure!(
                    front == first_front,
                    "rollback did not restore the original Front"
                );
                ensure!(
                    Some(selection) == original_selection.as_ref(),
                    "rollback did not restore the full package selection"
                );
            }
        } else {
            original_selection = Some(selection.clone());
            original = Some((
                profile.sequence,
                service.clone(),
                front.clone(),
                service_actr,
            ));
        }
        if let Some(old) = previous.replace(candidate) {
            old.shutdown();
            old.wait_for_shutdown().await;
        }
    }
    if let Some(last) = previous {
        last.shutdown();
        last.wait_for_shutdown().await;
    }
    Ok(())
}

async fn call_echo(
    profile: &RealmProfile,
    archive: Vec<u8>,
    front_key: &Path,
    package_key: &str,
    directory: &Path,
) -> Result<(ActrRef, ActrId)> {
    let (service, _) = profile
        .selection
        .as_ref()
        .context("active selection")?
        .selected()
        .map_err(anyhow::Error::msg)?;
    let target = service.actr_type().map_err(anyhow::Error::msg)?;
    let config = front_config(profile, service, front_key, package_key, directory)?;
    let candidate = Node::from_config_file(&config)
        .await?
        .attach_front(&WorkloadPackage::new(archive), &target)
        .await?
        .register(&profile.issuer.url)
        .await?
        .start()
        .await?;
    let actr = candidate.discover_service(&target).await?;
    let message = format!("package-release-{}", profile.sequence);
    let response = candidate
        .call_remote(
            actr.clone(),
            EchoRequest {
                message: message.clone(),
            },
            30_000,
        )
        .await?;
    ensure!(
        response.reply.ends_with(&message),
        "Echo RPC did not return the request"
    );
    Ok((candidate, actr))
}

fn front_config(
    profile: &RealmProfile,
    service: &RealmPackage,
    front_key: &Path,
    package_key: &str,
    directory: &Path,
) -> Result<PathBuf> {
    let signaling = profile
        .provider
        .signaling
        .iter()
        .min_by_key(|endpoint| endpoint.priority)
        .context("no signaling endpoint")?;
    let quote = |value: &str| serde_json::to_string(value).expect("JSON string");
    let ice_urls = |kind: &str| {
        let insecure = format!("{kind}:");
        let secure = format!("{kind}s:");
        profile
            .provider
            .ice
            .iter()
            .flat_map(|endpoint| &endpoint.urls)
            .filter(|url| url.starts_with(&insecure) || url.starts_with(&secure))
            .collect::<Vec<_>>()
    };
    std::fs::create_dir_all(directory)?;
    let config = directory.join("actr.toml");
    std::fs::write(
        &config,
        format!(
            "edition = 1\n[signaling]\nurl = {}\n[issuer_endpoint]\nurl = {}\n[deployment]\nrealm = {}\nrealm_client_key = {}\n[hyper]\ndata_dir = {}\n[discovery]\nvisible = false\n[webrtc]\nforce_relay = true\nstun_urls = {}\nturn_urls = {}\n[[acl.rules]]\npermission = \"allow\"\ntype = {}\nrealm = \"self\"\n[[trust]]\nkind = \"static\"\npubkey_b64 = {}\n",
            quote(&signaling.url),
            quote(&profile.issuer.url),
            quote(&profile.realm.name),
            quote(front_key.to_str().context("non-UTF-8 Front key path")?),
            quote(directory.to_str().context("non-UTF-8 runtime directory")?),
            serde_json::to_string(&ice_urls("stun"))?,
            serde_json::to_string(&ice_urls("turn"))?,
            quote(&service.r#type),
            quote(package_key),
        ),
    )?;
    Ok(config)
}
