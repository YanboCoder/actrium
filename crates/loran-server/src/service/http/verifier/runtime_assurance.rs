//! Read-only projection of a current confidential execution admission.
//! Controlled OCI requires both live admission and a separately approved closed network.
use super::attestation::ledger::{self, RuntimeProjection as Record};
use super::*;
use actr_pack::ActrPackageManifest;
use actr_protocol::{
    app_profile::jcs,
    verifier::compute::{
        Binding, TICKET_DOMAIN,
        context::{Context as Execution, Purpose},
        execution::Grant,
        proofs::CurrentResult,
    },
};
use ed25519_dalek::VerifyingKey;
use loran_asp::{
    protocol::{accelerator::Owner, local::SignedRelease},
    store::{
        Service, Store,
        runtime_projection::{self, Placement},
    },
};
use loran_publisher_registry::{PublisherRegistryManager, manager::PackageSigningKey};
use platform::config::verifier::RuntimeAssuranceConfig;
use serde::Deserialize;
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::sync::Arc;
use uuid::Uuid;

pub(super) struct Source {
    realm: String,
    service_id: Uuid,
    hardware_profile: [u8; 32],
    authority: SqlitePool,
    baseline_endpoint: Option<(reqwest::Client, String)>,
    controlled_oci: Option<ControlledOci>,
}

#[derive(Clone)]
struct ControlledOci {
    release_and_syd: [[u8; 32]; 2],
    authority: ControlledOciAuthority,
}

#[derive(Clone)]
enum ControlledOciAuthority {
    Operator(VerifyingKey),
    DirectTest(Arc<Store>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Audit {
    context: [String; 24],
    grant: Grant,
}

struct RuntimeEvidence<'a> {
    execution: &'a Execution,
    grant: &'a Grant,
    placement: &'a Placement,
}

pub(super) struct Current {
    pub(super) admission: [u8; 16],
    pub(super) execution: Execution,
    pub(super) guest_key_digest: Option<[u8; 32]>,
    pub(super) authority_digest: Option<[u8; 32]>,
    subject: ActrStateRef,
    scope: [u8; 32],
    pub(super) not_after_ms: u64,
    warnings: Vec<String>,
    pub(super) controlled: bool,
}

impl Source {
    pub(super) fn is_for_realm(&self, realm: &str) -> bool {
        self.realm == realm
    }

    pub(super) fn new(config: &RuntimeAssuranceConfig) -> anyhow::Result<Self> {
        let database = |path: &Path| -> anyhow::Result<SqlitePool> {
            anyhow::ensure!(
                path.is_absolute() && path.symlink_metadata()?.is_file(),
                "expected an existing runtime assurance database at an absolute path"
            );
            Ok(SqlitePoolOptions::new()
                .max_connections(2)
                .acquire_timeout(Duration::from_secs(2))
                .connect_lazy_with(
                    SqliteConnectOptions::new()
                        .filename(path)
                        .read_only(true)
                        .busy_timeout(Duration::from_secs(1)),
                ))
        };
        anyhow::ensure!(
            !config.service_id.is_nil()
                && actr_protocol::uri::parse_realm_name(&config.realm).is_ok(),
            "invalid runtime assurance placement"
        );
        let hardware_profile = decode_digest(&config.hardware_profile_sha256)
            .filter(|digest| *digest != [0; 32])
            .ok_or_else(|| anyhow::anyhow!("missing approved hardware profile"))?;
        let baseline_endpoint = config
            .baseline_status_port
            .map(|port| {
                anyhow::ensure!(port != 0, "invalid compute baseline status port");
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(5))
                    .build()?;
                Ok::<_, anyhow::Error>((
                    client,
                    format!("http://127.0.0.1:{port}{}", baseline_status::PATH),
                ))
            })
            .transpose()?;
        let controlled_oci = config
            .controlled_oci
            .as_ref()
            .map(|policy| {
                anyhow::ensure!(
                    baseline_endpoint.is_some(),
                    "controlled OCI requires release baseline status"
                );
                let pin = |raw: &str| {
                    decode_digest(raw)
                        .filter(|digest| *digest != [0; 32])
                        .ok_or_else(|| anyhow::anyhow!("invalid controlled OCI pin"))
                };
                let authority = match (policy.operator_public_key.as_deref(), policy.direct_test) {
                    (Some(configured), false) => {
                        let operator = VerifyingKey::from_bytes(&pin(configured)?)?;
                        anyhow::ensure!(!operator.is_weak(), "invalid controlled OCI operator");
                        ControlledOciAuthority::Operator(operator)
                    }
                    (None, true) => ControlledOciAuthority::DirectTest(Arc::new(
                        Store::open_read_only(&config.asp_store)?,
                    )),
                    _ => anyhow::bail!("invalid controlled OCI deployment authority"),
                };
                Ok::<_, anyhow::Error>(ControlledOci {
                    release_and_syd: [
                        pin(&policy.release_attestation_sha256)?,
                        pin(&policy.syd_policy_sha256)?,
                    ],
                    authority,
                })
            })
            .transpose()?;
        Ok(Self {
            realm: config.realm.clone(),
            service_id: config.service_id,
            hardware_profile,
            authority: database(&config.asp_store)?,
            baseline_endpoint,
            controlled_oci,
        })
    }

    pub(super) async fn read(
        &self,
        server: &Verifier,
        context: &Context,
        actor: &ActrId,
        identity: &Identity,
        now: u64,
    ) -> Result<Current> {
        let record = self.current_record(actor, now).await?;
        let placement = self.current_placement(&record, now).await?;
        let (execution, grant, egress_closed) =
            self.authenticate(context, actor, identity, &record, &placement, now)?;
        let visibility_ceiling = u64::try_from(placement.expires_ms).map_err(|_| Error::Invalid)?;
        let (baseline_deadline, authority_digest) = self
            .baseline_deadline(context, &execution.realm, &record, &grant)
            .await?;
        let signed_claims = &grant.ticket["claims"];
        if !admission_matches_authority(signed_claims, authority_digest) {
            return Err(Error::Changed);
        }
        let guest_key_digest = signed_claims["guest_sign"]
            .as_str()
            .and_then(decode_digest)
            .filter(|raw| VerifyingKey::from_bytes(raw).is_ok_and(|key| !key.is_weak()))
            .map(|raw| hash_bytes(&raw));
        let mut not_after_ms = grant
            .claims
            .not_after_ms
            .min(visibility_ceiling)
            .min(baseline_deadline);
        let eligible = signed_claims["reporter_bound"] == json!(true)
            && closed_oci_matches(
                self.controlled_oci
                    .as_ref()
                    .map(|policy| policy.release_and_syd),
                &signed_claims["closed_oci_network"],
                &signed_claims["guest_log_capture"],
                baseline_deadline != u64::MAX,
                egress_closed,
                grant.assessment.warnings.is_empty(),
            );
        let mut controlled = false;
        if eligible {
            let runtime = RuntimeEvidence {
                execution: &execution,
                grant: &grant,
                placement: &placement,
            };
            if let Some(manifest) = self
                .verified_local_manifest(server, context, &runtime, now)
                .await?
            {
                let mut connection = server.pool.acquire().await?;
                let report = state::load(&mut connection, actor).await?;
                drop(connection);
                if let Some(report) = report
                    && report.state()? == &execution.subject
                    && report.evidence.policy_digest.as_ref() == context.policy.digest
                    && evidence_digest(&report.evidence).map_err(|_| Error::Invalid)?
                        == execution.subject.actr_state_digest.as_ref()
                    && let Ok(assurance) = report.assurance(context, now)
                    && let Some(claims) = assurance.claims.as_ref()
                    && package::compare_manifest(
                        context,
                        &identity.kind,
                        &report.evidence,
                        &manifest,
                        None,
                    )?
                    && closed_report(&context.policy, &report.evidence)
                {
                    controlled = true;
                    not_after_ms = not_after_ms.min(claims.not_after_ms);
                }
            }
        }
        Ok(Current {
            admission: grant.claims.id,
            scope: hash_json(
                "actrium/discovery-runtime-scope/1",
                json!([
                    execution.instance_id,
                    execution.service_id,
                    execution.deployment_revision,
                    execution.lease_generation,
                    hex::encode(execution.deployment_digest),
                    hex::encode(context.profile_sha256)
                ]),
            ),
            subject: execution.subject.clone(),
            execution,
            guest_key_digest,
            authority_digest,
            not_after_ms,
            controlled,
            warnings: grant.assessment.warnings,
        })
    }

    /// Treat every instance of this configured package as measured. This
    /// prevents a replaced or stopped instance from falling back to ordinary
    /// authorization while the configured Service still exists.
    pub(super) async fn targets(&self, actor: &ActrId, identity: &Identity) -> Result<bool> {
        if actor.realm != self.realm {
            return Ok(false);
        }
        let historical = ledger::historically_targets(
            &self.authority,
            self.service_id.to_string(),
            actor.to_string_repr(),
        )
        .await?;
        if historical {
            return Ok(true);
        }
        let document = runtime_projection::service_document(&self.authority, self.service_id)
            .await?
            .ok_or(Error::Unavailable)?;
        let service: Service = serde_json::from_str(&document).map_err(|_| Error::Invalid)?;
        if service.id != self.service_id
            || service
                .realm
                .as_deref()
                .is_some_and(|realm| realm != self.realm)
        {
            return Err(Error::Changed);
        }
        Ok(
            service.actr_id.as_deref() == Some(actor.to_string_repr().as_str())
                || service.package.service.actor_type == identity.kind.to_program_identity(),
        )
    }

    /// Authenticate the current deployment scope and independently verify the
    /// detached Service metadata and Publisher identity.
    async fn verified_local_manifest(
        &self,
        server: &Verifier,
        context: &Context,
        runtime: &RuntimeEvidence<'_>,
        now: u64,
    ) -> Result<Option<ActrPackageManifest>> {
        let Some(policy) = &self.controlled_oci else {
            return Ok(None);
        };
        let claims = &runtime.grant.ticket["claims"];
        let (Some(release_digest), Some(manifest_digest)) = (
            claims["release_digest"].as_str().and_then(decode_digest),
            claims["manifest_digest"].as_str().and_then(decode_digest),
        ) else {
            return Ok(None);
        };
        let owner: Owner =
            serde_json::from_str(&runtime.placement.owner).map_err(|_| Error::Invalid)?;
        let service: Service =
            serde_json::from_str(&runtime.placement.document).map_err(|_| Error::Invalid)?;
        let (release, raw_manifest, signature, manifest_lock) = match &policy.authority {
            ControlledOciAuthority::Operator(operator) => {
                let Some(record) =
                    runtime_projection::local_metadata(&self.authority, self.service_id).await?
                else {
                    return Ok(None);
                };
                if record.operator != operator.as_bytes() {
                    return Err(Error::Trust);
                }
                let signed: SignedRelease =
                    serde_json::from_slice(&record.approval).map_err(|_| Error::Invalid)?;
                signed
                    .verify(operator, owner.pool_id, &signed.release.audience, now)
                    .map_err(|_| Error::Trust)?;
                (
                    signed.release,
                    record.manifest,
                    record.signature,
                    record.manifest_lock,
                )
            }
            ControlledOciAuthority::DirectTest(asp) => {
                let asp = asp.clone();
                let service = self.service_id;
                let metadata = tokio::task::spawn_blocking(move || {
                    asp.direct_test_runtime_metadata(service, owner.operation_id, owner.revision)
                })
                .await
                .map_err(|_| Error::Unavailable)?
                .map_err(|_| Error::Trust)?;
                if metadata
                    .approval
                    .deployment
                    .digest()
                    .map_err(|_| Error::Invalid)?
                    != runtime.execution.deployment_digest
                {
                    return Err(Error::Changed);
                }
                (
                    metadata.approval.release,
                    metadata.manifest,
                    metadata.signature,
                    metadata.manifest_lock,
                )
            }
        };
        if release.guest_log
            || !release.public_only
            || release.issued_ms > now
            || release.pool_id != owner.pool_id
            || release.policy != actr_protocol::verifier::compute::POLICY_VERSION
            || release.service_id != self.service_id
            || release.digest().map_err(|_| Error::Invalid)? != release_digest
            || decode_digest(&release.manifest_sha256) != Some(manifest_digest)
            || decode_digest(&release.package.service.sha256)
                != Some(runtime.execution.archive_digest)
            || decode_digest(&release.model_sha256) != Some(runtime.execution.model_digest)
            || decode_digest(&release.hardware_profile_sha256) != Some(self.hardware_profile)
            || release.resources != service.resources()
            || serde_json::to_value(&release.package).map_err(|_| Error::Invalid)?
                != serde_json::to_value(&service.package).map_err(|_| Error::Invalid)?
        {
            return Err(Error::Changed);
        }
        let selection = context.profile.selection.as_ref().ok_or(Error::Missing)?;
        let manifest = release
            .verify_manifest_lock(
                selection,
                raw_manifest.as_bytes(),
                &signature,
                manifest_lock.as_deref(),
            )
            .map_err(|_| Error::Invalid)?;
        if !service.deployment.as_ref().is_some_and(|deployment| {
            deployment
                .dependencies
                .keys()
                .eq(manifest.dependencies.keys())
        }) || !manifest.workload.http.is_empty()
            || !manifest.workload.config.is_empty()
            || !manifest.host.optional_capabilities.is_empty()
            || manifest
                .host
                .required_capabilities
                .iter()
                .any(|capability| capability == OCI_GUEST_LOG_CAPABILITY)
        {
            return Ok(None);
        }
        let registry = PublisherRegistryManager::new(server.pool.clone());
        let trusted = matches!(
            registry
                .package_signing_key(&manifest.actr.publisher, &manifest.signature.key_id)
                .await,
            Ok(PackageSigningKey::Trusted(info))
                if info.public_key == release.package.service.public_key
        );
        Ok(trusted.then_some(manifest))
    }

    async fn baseline_deadline(
        &self,
        context: &Context,
        realm: &str,
        record: &Record,
        grant: &Grant,
    ) -> Result<(u64, Option<[u8; 32]>)> {
        let Some((commitment, hardware_findings)) = self.baseline_audit(record).await? else {
            return if self.baseline_endpoint.is_none() {
                Ok((u64::MAX, None))
            } else {
                Err(Error::Missing)
            };
        };
        let (client, url) = self
            .baseline_endpoint
            .as_ref()
            .ok_or(Error::NotConfigured)?;
        let expected_findings = hash_json(
            "actrium/compute-release-findings/1",
            json!([hex::encode(hardware_findings), hex::encode(commitment)]),
        );
        if expected_findings != grant.assessment.findings_digest {
            return Err(Error::Invalid);
        }
        let request = baseline_status::Request {
            receipt: grant.claims.id,
            nonce: rand::random(),
        };
        let mut response = client
            .post(url)
            .json(&request)
            .send()
            .await
            .map_err(|_| Error::Unavailable)?;
        if !response.status().is_success() {
            return Err(Error::Unavailable);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
            if chunk.len() > baseline_status::MAX_RESPONSE - body.len() {
                return Err(Error::Invalid);
            }
            body.extend_from_slice(&chunk);
        }
        let status: baseline_status::Response =
            serde_json::from_slice(&body).map_err(|_| Error::Invalid)?;
        let signature = hex::decode(status.signature).map_err(|_| Error::Invalid)?;
        if status.authority_digest == [0; 32] {
            return Err(Error::Invalid);
        }
        let input = baseline_status::input(
            realm,
            &request,
            &commitment,
            &status.authority_digest,
            status.deadline_ms,
        );
        let key = context.config.key().map_err(|_| Error::Trust)?;
        check_proof(&key, &input, &signature).map_err(|_| Error::Invalid)?;
        if now_ms() >= status.deadline_ms {
            return Err(Error::Expired);
        }
        Ok((status.deadline_ms, Some(status.authority_digest)))
    }

    async fn baseline_audit(&self, record: &Record) -> Result<Option<([u8; 32], [u8; 32])>> {
        let row = ledger::baseline_audit(&self.authority, &record.id).await?;
        row.map(|(commitment, findings)| {
            Ok((
                commitment.try_into().map_err(|_| Error::Invalid)?,
                findings.try_into().map_err(|_| Error::Invalid)?,
            ))
        })
        .transpose()
    }

    async fn current_record(&self, actor: &ActrId, now: u64) -> Result<Record> {
        let records = ledger::current_runtime(
            &self.authority,
            self.service_id.to_string(),
            actor.to_string_repr(),
            i64::try_from(now).map_err(|_| Error::Invalid)?,
        )
        .await?;
        if records.len() != 1 {
            return Err(Error::Missing);
        }
        records.into_iter().next().ok_or(Error::Missing)
    }

    async fn current_placement(&self, record: &Record, now: u64) -> Result<Placement> {
        runtime_projection::placement(
            &self.authority,
            self.service_id,
            record.generation,
            &record.instance,
            i64::try_from(now).map_err(|_| Error::Invalid)?,
        )
        .await?
        .ok_or(Error::Missing)
    }

    fn authenticate(
        &self,
        context: &Context,
        actor: &ActrId,
        identity: &Identity,
        row: &Record,
        placement: &Placement,
        now: u64,
    ) -> Result<(Execution, Grant, bool)> {
        let audit: Audit = serde_json::from_value(
            actr_protocol::signed_json::parse(&row.projection).map_err(|_| Error::Invalid)?,
        )
        .map_err(|_| Error::Invalid)?;
        let execution = execution(&audit)?;
        let grant = audit.grant;
        let current = CurrentResult {
            id: row.id.as_slice().try_into().map_err(|_| Error::Invalid)?,
            revocation_generation: row.generation.try_into().map_err(|_| Error::Invalid)?,
            deadline_ms: row
                .expires
                .min(row.deadline)
                .try_into()
                .map_err(|_| Error::Invalid)?,
        };
        if now >= current.deadline_ms
            || i64::try_from(now).map_err(|_| Error::Invalid)? >= placement.expires_ms
        {
            return Err(Error::Expired);
        }
        let key = context.config.key().map_err(|_| Error::Trust)?;
        grant
            .receipt(&grant.signature_bytes().map_err(|_| Error::Invalid)?)
            .verify_default(&execution, &current, self.hardware_profile, &key, now)
            .map_err(|_| Error::Invalid)?;
        let claims = &grant.ticket["claims"];
        let ticket_signature = grant.ticket["signature"]
            .as_str()
            .and_then(|s| hex::decode(s).ok())
            .ok_or(Error::Invalid)?;
        check_proof(&key, jcs(claims).as_bytes(), &ticket_signature).map_err(|_| Error::Invalid)?;
        let context_commitment = Binding::parse(&audit.context)
            .map_err(|_| Error::Invalid)?
            .context;
        if claims["domain"] != TICKET_DOMAIN
            || claims["id"] != hex::encode(current.id)
            || claims["context"] != hex::encode(context_commitment)
            || claims["profile"] != hex::encode(context.profile_sha256)
            || execution.profile_sequence != context.profile.sequence
            || execution.realm != actor.realm
            || execution.subject.actr_id != actor.to_string_repr()
            || execution.subject.principal_id != principal_id(&actor.realm, &identity.member)
            || identity.public_key.as_deref().map(hash_bytes) != Some(execution.actr_key_digest)
            || execution.service_id != self.service_id
            || execution.instance_id.to_string() != row.instance
            || execution.lease_generation != current.revocation_generation
        {
            return Err(Error::Changed);
        }
        let owner: Owner = serde_json::from_str(&placement.owner).map_err(|_| Error::Invalid)?;
        let service: Service =
            serde_json::from_str(&placement.document).map_err(|_| Error::Invalid)?;
        let deployment = service.deployment.as_ref().ok_or(Error::Missing)?;
        let reference = deployment.package_ref.as_deref().ok_or(Error::Missing)?;
        let package = context
            .profile
            .selection
            .as_ref()
            .and_then(|selection| selection.packages.get(reference))
            .ok_or(Error::Missing)?;
        owner.validate().map_err(|_| Error::Invalid)?;
        // The historical ledger column is named assignment, but register()
        // stores the signed compute deployment digest there.
        if execution.deployment_digest.as_slice() != row.assignment
            || owner.service_id != self.service_id
            || owner.instance_id != execution.instance_id
            || owner.revision != execution.deployment_revision
            || owner.release_digest != execution.archive_digest
            || service.pool_id != Some(owner.pool_id)
            || placement.issued_ms > i64::try_from(now).map_err(|_| Error::Invalid)?
            || service.id != self.service_id
            || service.state != "running"
            || service.revision != owner.revision
            || service.actr_id.as_deref() != Some(execution.subject.actr_id.as_str())
            || deployment.realm != actor.realm
            || deployment.profile_sequence != execution.profile_sequence
            || deployment
                .realm_profile
                .as_deref()
                .map(|doc| hash_bytes(doc.as_bytes()))
                != Some(context.profile_sha256)
            || package.r#type != identity.kind.to_program_identity()
            || package.fixed_digest().and_then(decode_digest) != Some(execution.archive_digest)
        {
            return Err(Error::Changed);
        }
        Ok((
            execution,
            grant,
            has_closed_egress(deployment)
                && deployment
                    .dependencies
                    .keys()
                    .eq(package.dependencies.keys()),
        ))
    }
}

fn admission_matches_authority(claims: &serde_json::Value, current: Option<[u8; 32]>) -> bool {
    current.is_none_or(|digest| claims["authority_digest"] == json!(hex::encode(digest)))
}

fn closed_oci_matches(
    approved: Option<[[u8; 32]; 2]>,
    observed: &serde_json::Value,
    guest_log_capture: &serde_json::Value,
    live_baseline: bool,
    no_grants: bool,
    no_warnings: bool,
) -> bool {
    guest_log_capture == &json!(false)
        && live_baseline
        && no_grants
        && no_warnings
        && approved.is_some_and(|pins| *observed == json!(pins.map(hex::encode)))
}

fn has_closed_egress(deployment: &loran_asp::protocol::Deployment) -> bool {
    deployment.package.profile == "actr.container/1"
        && deployment.public_https.is_empty()
        && deployment.streaming_https.is_empty()
        && deployment.http_terminals.is_empty()
        && deployment.workload_config.is_empty()
}

/// The GPU is classified only on this hardware-appraised path. It does not
/// acquire a generic no-egress classification in the Realm's Host catalog.
fn closed_report(policy: &LoadedPolicy, evidence: &SubmitActrStateEvidenceRequest) -> bool {
    let (Some(workload), Some(capabilities), Some(host)) =
        (&evidence.workload, &evidence.capabilities, &evidence.host)
    else {
        return false;
    };
    if workload.profile != OCI_PROFILE
        || host.isolation_profile != "oci"
        || host.debug_enabled == Some(true)
        || !capabilities.components.is_empty()
        || capabilities
            .requested_capabilities
            .iter()
            .any(|capability| capability.optional_request)
    {
        return false;
    }
    let mut requested: Vec<_> = capabilities
        .requested_capabilities
        .iter()
        .map(|capability| capability.capability_id.as_str())
        .collect();
    requested.sort_unstable();
    if requested != ["actr.receive", "fs.data.read-only", "gpu.cuda"]
        && requested != ["actr.call", "actr.receive", "fs.data.read-only", "gpu.cuda"]
    {
        return false;
    }
    let (result, findings) = policy.evaluate(evidence, true, true);
    match result {
        AssuranceResult::Controlled => findings.is_empty(),
        AssuranceResult::Unknown => {
            findings.len() == 1
                && findings[0].code == "UNCLASSIFIED_CAPABILITY"
                && findings[0].capability_id.as_deref() == Some("gpu.cuda")
        }
        _ => false,
    }
}

fn execution(audit: &Audit) -> Result<Execution> {
    let f = &audit.context;
    let digest = |i: usize| decode_digest(&f[i]).ok_or(Error::Invalid);
    let number = |i: usize| f[i].parse::<u64>().map_err(|_| Error::Invalid);
    let uuid = |i: usize| Uuid::parse_str(&f[i]).map_err(|_| Error::Invalid);
    let claims = &audit.grant.ticket["claims"];
    let artifact = |name: &str| {
        claims[name]
            .as_str()
            .and_then(decode_digest)
            .ok_or(Error::Invalid)
    };
    let challenge = &audit.grant.challenge;
    if f[19] != "runtime-admission"
        || f[18] != "runtime-verifier"
        || audit.grant.claims.id != challenge.id
    {
        return Err(Error::Invalid);
    }
    let execution = Execution {
        challenge_id: challenge.id,
        nonce: challenge.nonce,
        realm: f[3].clone(),
        subject: ActrStateRef {
            actr_id: f[4].clone(),
            principal_id: f[5].clone(),
            revision: number(6)?,
            actr_state_digest: digest(7)?.to_vec().into(),
        },
        actr_key_digest: digest(8)?,
        instance_id: uuid(9)?,
        service_id: uuid(10)?,
        deployment_revision: number(11)?,
        lease_generation: number(12)?,
        profile_sequence: number(13)?,
        policy_digest: digest(14)?,
        deployment_digest: digest(15)?,
        reference_digest: digest(16)?,
        launch_digest: digest(17)?,
        audience: f[18].clone(),
        purpose: Purpose::RuntimeAdmission,
        model_digest: artifact("model_digest")?,
        archive_digest: artifact("archive_digest")?,
        recipient_key_digest: digest(21)?,
        channel_digest: digest(22)?,
        expires_at_ms: challenge.expires_ms,
    };
    if execution.fields().map_err(|_| Error::Invalid)? != *f {
        return Err(Error::Invalid);
    }
    Ok(execution)
}

pub(super) async fn project(
    server: &Verifier,
    caller: &Caller,
    context: &Context,
    actor: &ActrId,
    identity: &Identity,
    auth: super::query::TargetAuthorization<'_>,
) -> Result<ActrAssurance> {
    let source = server
        .runtime_assurance
        .as_ref()
        .filter(|source| source.realm == actor.realm)
        .ok_or(Error::Missing)?;
    let now = now_ms();
    let current = source.read(server, context, actor, identity, now).await?;
    let result = if current.controlled {
        AssuranceResult::Controlled
    } else {
        AssuranceResult::Unknown
    };
    let mut findings = vec![
        Finding {
            code: "CONFIDENTIAL_RUNTIME_VERIFIED".into(),
            result: result as i32,
            capability_id: None,
        },
        Finding {
            code: "CONFIDENTIAL_RUNTIME_SCOPE".into(),
            result: result as i32,
            capability_id: Some(hex::encode(current.scope)),
        },
    ];
    findings.extend(current.warnings.into_iter().map(|code| Finding {
        code,
        result: AssuranceResult::Unknown as i32,
        capability_id: None,
    }));
    if current.controlled {
        findings.push(Finding {
            code: "CONFIDENTIAL_OCI_EGRESS_CLOSED".into(),
            result: AssuranceResult::Controlled as i32,
            capability_id: None,
        });
    }
    let claims = AssuranceClaims {
        layout_version: LAYOUT_VERSION,
        subject: Some(current.subject.clone()),
        policy_digest: context.policy.digest.to_vec().into(),
        result: result as i32,
        findings,
        issued_at_ms: now,
        not_after_ms: current
            .not_after_ms
            .min(now.saturating_add(context.policy.ttl_ms)),
    };
    let signature = server
        .sign(
            &actor.realm,
            &context.config,
            &actr_assurance_input(&claims).map_err(|_| Error::Invalid)?,
        )
        .await?;
    let latest = match auth {
        super::query::TargetAuthorization::IndirectBinding { scope, actr_id } => {
            let latest = super::query::recheck_indirect_binding(
                server,
                caller,
                &claims.policy_digest,
                context.profile_sha256,
                scope,
                actor,
                identity,
                actr_id,
            )
            .await?;
            source
                .read(server, &latest, actor, identity, now_ms())
                .await?
        }
        super::query::TargetAuthorization::SelfCaller
        | super::query::TargetAuthorization::Direct { .. } => {
            let mut tx = server.pool.begin().await?;
            let latest = server
                .context(&mut tx, caller, &claims.policy_digest)
                .await?;
            if latest.profile_sha256 != context.profile_sha256 {
                return Err(Error::Changed);
            }
            let registered = super::identity(&mut tx, actor)
                .await?
                .ok_or(Error::Missing)?;
            if registered.kind != identity.kind
                || registered.client != identity.client
                || registered.member != identity.member
                || registered.public_key != identity.public_key
            {
                return Err(Error::Changed);
            }
            if let super::query::TargetAuthorization::Direct { is_service } = auth {
                super::query::authorize_target(
                    &mut tx,
                    super::query::selection_for_caller(&latest, caller)?,
                    caller,
                    actor,
                    &registered,
                    is_service,
                )
                .await?;
            }
            tx.commit().await?;
            source
                .read(server, &latest, actor, &registered, now_ms())
                .await?
        }
    };
    if latest.admission != current.admission
        || latest.subject != current.subject
        || latest.scope != current.scope
        || latest.authority_digest != current.authority_digest
        || latest.controlled != current.controlled
        || latest.not_after_ms < claims.not_after_ms
        || now_ms() >= claims.not_after_ms
    {
        return Err(Error::Changed);
    }
    Ok(ActrAssurance {
        claims: Some(claims),
        signature: signature.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fixture() -> anyhow::Result<(Source, ActrId)> {
        let authority = SqlitePool::connect("sqlite::memory:").await?;
        let service_id = Uuid::from_u128(1);
        let actor = canonical_actr_id("1.demo@example.test").map_err(anyhow::Error::msg)?;
        sqlx::raw_sql(
            "CREATE TABLE compute_v1_launch (instance TEXT, service TEXT, assignment BLOB,
                 generation INTEGER, deadline INTEGER, retired INTEGER, ready BLOB);
             CREATE TABLE compute_v1_scope (instance TEXT, scope TEXT, result BLOB, revoked INTEGER);
             CREATE TABLE compute_v1_challenge (id BLOB, result BLOB, instance TEXT,
                 scope TEXT, expires INTEGER, consumed INTEGER);
             CREATE TABLE compute_v1_receipt (id BLOB, projection BLOB);
             INSERT INTO compute_v1_scope VALUES ('first','runtime-admission',X'01',0);
             INSERT INTO compute_v1_challenge VALUES (X'01',X'01','first','runtime-admission',300,1);",
        )
        .execute(&authority)
        .await?;
        sqlx::query("INSERT INTO compute_v1_launch VALUES ('first',?,X'01',7,400,0,X'01')")
            .bind(service_id.to_string())
            .execute(&authority)
            .await?;
        sqlx::query("INSERT INTO compute_v1_receipt VALUES (X'01',?)")
            .bind(
                json!({"context":["","","","",actor.to_string_repr()]})
                    .to_string()
                    .into_bytes(),
            )
            .execute(&authority)
            .await?;
        sqlx::raw_sql(
            "CREATE TABLE services (id TEXT, document TEXT);
             CREATE TABLE accelerator_leases (generation INTEGER, pool_id TEXT, slot INTEGER,
                 instance_id TEXT, owner TEXT, issued_ms INTEGER, expires_ms INTEGER, state TEXT);
             INSERT INTO accelerator_leases VALUES (7,'pool',0,'first','{}',50,200,'active');",
        )
        .execute(&authority)
        .await?;
        sqlx::query("INSERT INTO services VALUES (?, '{}')")
            .bind(service_id.to_string())
            .execute(&authority)
            .await?;
        Ok((
            Source {
                realm: actor.realm.clone(),
                service_id,
                hardware_profile: [1; 32],
                authority,
                baseline_endpoint: None,
                controlled_oci: None,
            },
            actor,
        ))
    }

    #[test]
    fn admission_cannot_cross_an_authority_replacement() {
        let digest = [9; 32];
        let signed = json!({"authority_digest":hex::encode(digest)});
        assert!(admission_matches_authority(&signed, Some(digest)));
        assert!(!admission_matches_authority(&signed, Some([8; 32])));
        assert!(!admission_matches_authority(&json!({}), Some(digest)));
        assert!(admission_matches_authority(&json!({}), None));
    }

    #[test]
    fn controlled_requires_matching_signed_network_and_independent_policy() {
        let pins = [[1; 32], [2; 32]];
        let approval = Some(pins);
        let observation = json!(pins.map(hex::encode));
        let log_disabled = json!(false);
        assert!(closed_oci_matches(
            approval,
            &observation,
            &log_disabled,
            true,
            true,
            true
        ));

        for (live, no_grants, no_warnings) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            assert!(!closed_oci_matches(
                approval,
                &observation,
                &log_disabled,
                live,
                no_grants,
                no_warnings
            ));
        }
        for unmatched in [
            json!(null),
            json!([[9; 32], [2; 32]].map(hex::encode)),
            json!([[1; 32], [9; 32]].map(hex::encode)),
        ] {
            assert!(!closed_oci_matches(
                approval,
                &unmatched,
                &log_disabled,
                true,
                true,
                true
            ));
        }
        for capture in [json!(null), json!(true), json!("false")] {
            assert!(!closed_oci_matches(
                approval,
                &observation,
                &capture,
                true,
                true,
                true
            ));
        }
        assert!(!closed_oci_matches(
            None,
            &observation,
            &log_disabled,
            true,
            true,
            true
        ));
    }

    #[tokio::test]
    async fn controlled_configuration_requires_independent_valid_operator_and_baseline() {
        use platform::config::verifier::ControlledOciConfig;

        let asp = tempfile::NamedTempFile::new().unwrap();
        let signing = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let approved = ControlledOciConfig {
            operator_public_key: Some(hex::encode(signing.verifying_key().to_bytes())),
            direct_test: false,
            release_attestation_sha256: hex::encode([1; 32]),
            syd_policy_sha256: hex::encode([2; 32]),
        };
        let mut config = RuntimeAssuranceConfig {
            realm: "example@example.test".into(),
            service_id: Uuid::from_u128(1),
            asp_store: asp.path().to_owned(),
            hardware_profile_sha256: hex::encode([3; 32]),
            baseline_status_port: Some(1),
            controlled_oci: Some(approved.clone()),
        };
        assert!(Source::new(&config).is_ok());
        config.baseline_status_port = None;
        assert!(Source::new(&config).is_err());
        config.baseline_status_port = Some(1);
        config.controlled_oci.as_mut().unwrap().operator_public_key = Some(hex::encode([0; 32]));
        assert!(Source::new(&config).is_err());
        config.controlled_oci = Some(approved);
        config.controlled_oci.as_mut().unwrap().syd_policy_sha256 = "missing".into();
        assert!(Source::new(&config).is_err());
    }

    #[test]
    fn measured_gpu_path_requires_exact_no_egress_report() {
        let policy = PrecheckPolicy::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../loran-platform/verifier/v1/rules.json"
        )))
        .unwrap();
        let host = parse_host_manifest(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../loran-platform/verifier/v1/oci-host.json"
        )))
        .unwrap();
        let mut policy = policy;
        policy
            .host_catalogs
            .retain(|entry| entry.workload_profile == OCI_PROFILE);
        let loaded = LoadedPolicy::new(&policy, vec![host.clone()]).unwrap();
        let mut report = SubmitActrStateEvidenceRequest {
            workload: Some(WorkloadFacts {
                profile: OCI_PROFILE.into(),
                ..Default::default()
            }),
            capabilities: Some(CapabilityFacts {
                catalog_digest: Some(host.catalog_digest().to_vec().into()),
                requested_capabilities: ["actr.receive", "fs.data.read-only", "gpu.cuda"]
                    .into_iter()
                    .map(|name| RequestedCapability {
                        capability_id: name.into(),
                        optional_request: false,
                    })
                    .collect(),
                ..Default::default()
            }),
            host: Some(HostFacts {
                isolation_profile: "oci".into(),
                debug_enabled: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(closed_report(&loaded, &report));
        report.host.as_mut().unwrap().debug_enabled = Some(true);
        assert!(!closed_report(&loaded, &report));
        report.host.as_mut().unwrap().debug_enabled = Some(false);
        assert!(closed_report(&loaded, &report));
        report
            .capabilities
            .as_mut()
            .unwrap()
            .requested_capabilities
            .push(RequestedCapability {
                capability_id: "actr.call".into(),
                optional_request: false,
            });
        assert!(closed_report(&loaded, &report));
        report
            .capabilities
            .as_mut()
            .unwrap()
            .requested_capabilities
            .push(RequestedCapability {
                capability_id: "net.https".into(),
                optional_request: false,
            });
        assert!(!closed_report(&loaded, &report));
        report
            .capabilities
            .as_mut()
            .unwrap()
            .requested_capabilities
            .pop();
        report
            .capabilities
            .as_mut()
            .unwrap()
            .requested_capabilities
            .pop();
        report
            .capabilities
            .as_mut()
            .unwrap()
            .requested_capabilities
            .push(RequestedCapability {
                capability_id: OCI_GUEST_LOG_CAPABILITY.into(),
                optional_request: false,
            });
        assert!(!closed_report(&loaded, &report));
        report
            .capabilities
            .as_mut()
            .unwrap()
            .requested_capabilities
            .pop();
        report.capabilities.as_mut().unwrap().catalog_digest = None;
        assert!(!closed_report(&loaded, &report));
    }

    #[tokio::test]
    async fn baseline_audit_is_bound_to_the_exact_runtime_receipt() -> anyhow::Result<()> {
        let (source, actor) = fixture().await?;
        let record = source.current_record(&actor, 100).await.unwrap();
        assert_eq!(source.baseline_audit(&record).await.unwrap(), None);
        sqlx::query(
            "CREATE TABLE compute_v1_release_baseline_audit
             (result BLOB PRIMARY KEY, commitment BLOB, hardware_findings BLOB)",
        )
        .execute(&source.authority)
        .await?;
        sqlx::query("INSERT INTO compute_v1_release_baseline_audit VALUES (X'02',X'00',X'00')")
            .execute(&source.authority)
            .await?;
        assert_eq!(source.baseline_audit(&record).await.unwrap(), None);
        sqlx::query("INSERT INTO compute_v1_release_baseline_audit VALUES (X'01',?,?)")
            .bind([3_u8; 32].as_slice())
            .bind([4_u8; 32].as_slice())
            .execute(&source.authority)
            .await?;
        assert_eq!(
            source.baseline_audit(&record).await.unwrap(),
            Some(([3; 32], [4; 32]))
        );
        sqlx::query(
            "UPDATE compute_v1_release_baseline_audit SET commitment=X'00' WHERE result=X'01'",
        )
        .execute(&source.authority)
        .await?;
        assert!(matches!(
            source.baseline_audit(&record).await,
            Err(Error::Invalid)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn runtime_projection_requires_the_actor_and_unambiguous_receipt() -> anyhow::Result<()> {
        let (source, actor) = fixture().await?;
        let record = source.current_record(&actor, 100).await.unwrap();
        assert_eq!(record.instance, "first");
        assert_eq!(record.assignment, [1]);
        assert_eq!(record.generation, 7);
        assert_eq!(record.deadline, 200);
        assert_eq!(record.id, [1]);
        assert_eq!(record.expires, 300);

        let other = canonical_actr_id("2.demo@example.test").map_err(anyhow::Error::msg)?;
        assert!(matches!(
            source.current_record(&other, 100).await,
            Err(Error::Missing)
        ));
        sqlx::query("INSERT INTO compute_v1_receipt SELECT id, projection FROM compute_v1_receipt")
            .execute(&source.authority)
            .await?;
        assert!(matches!(
            source.current_record(&actor, 100).await,
            Err(Error::Missing)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn compute_and_gpu_deadlines_are_exclusive() -> anyhow::Result<()> {
        let (source, actor) = fixture().await?;
        let record = source.current_record(&actor, 199).await.unwrap();
        assert!(source.current_placement(&record, 199).await.is_ok());
        assert!(source.current_placement(&record, 200).await.is_err());
        assert!(source.current_record(&actor, 200).await.is_err());
        assert!(source.current_record(&actor, 300).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn revoked_compute_or_fenced_gpu_cannot_project() -> anyhow::Result<()> {
        let (source, actor) = fixture().await?;
        let record = source.current_record(&actor, 100).await.unwrap();
        sqlx::query("UPDATE accelerator_leases SET state='fenced' WHERE generation=7")
            .execute(&source.authority)
            .await?;
        assert!(source.current_placement(&record, 100).await.is_err());
        sqlx::query("UPDATE compute_v1_scope SET revoked=1 WHERE instance='first'")
            .execute(&source.authority)
            .await?;
        assert!(source.current_record(&actor, 100).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn configured_and_retired_targets_cannot_fall_back_to_ordinary() -> anyhow::Result<()> {
        let (source, actor) = fixture().await?;
        let service_kind = ActrType::from_program_identity("example.org/service@1.0.0")?;
        let identity = Identity {
            kind: service_kind.clone(),
            member: "member".into(),
            client: "client".into(),
            public_key: Some(vec![3; 32]),
            owner: false,
        };
        // Historical receipts remain a downgrade fence after revocation, even
        // if the Service record cannot currently be read.
        sqlx::query("UPDATE compute_v1_scope SET revoked=1")
            .execute(&source.authority)
            .await?;
        assert!(source.targets(&actor, &identity).await.unwrap());

        let other = canonical_actr_id("2.demo@example.test").map_err(anyhow::Error::msg)?;
        assert!(source.targets(&other, &identity).await.is_err());
        let document = json!({
            "id":source.service_id,
            "name":"fixture",
            "package":{
                "name":"fixture", "profile":"actr.container/1", "front":null,
                "service":{
                    "sha256":hex::encode([4;32]),
                    "actor_type":service_kind.to_program_identity(),
                    "public_key":"key", "key_id":"key-id"
                }
            },
            "state":"running", "pool_id":null, "lease_id":null, "lease_until":null,
            "actr_id":null, "realm":source.realm.clone(), "revision":1, "deployment":null,
            "dependency_detail":null, "application":null
        });
        sqlx::query("UPDATE services SET document=?")
            .bind(document.to_string())
            .execute(&source.authority)
            .await?;
        assert!(source.targets(&other, &identity).await.unwrap());
        let mut unrelated = identity;
        unrelated.kind = ActrType::from_program_identity("example.org/other@1.0.0")?;
        assert!(!source.targets(&other, &unrelated).await.unwrap());
        Ok(())
    }

    #[tokio::test]
    async fn replacing_instance_fences_even_a_retained_old_receipt() -> anyhow::Result<()> {
        let (source, actor) = fixture().await?;
        let record = source.current_record(&actor, 100).await.unwrap();
        sqlx::query("INSERT INTO compute_v1_launch VALUES ('replacement',?,X'02',8,400,0,NULL)")
            .bind(source.service_id.to_string())
            .execute(&source.authority)
            .await?;
        sqlx::query(
            "INSERT INTO accelerator_leases VALUES (8,'pool',0,'replacement','{}',90,200,'active')",
        )
        .execute(&source.authority)
        .await?;
        assert!(source.current_record(&actor, 100).await.is_err());
        assert!(source.current_placement(&record, 100).await.is_err());
        Ok(())
    }
}
