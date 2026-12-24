//! Opt-in, authenticated Verifier for one operator-approved ASP Service.
//! Use a private loopback listener behind a confidential transport. A public
//! build has no hardware dependency, injected provider or routes by default.
use super::super::baseline_status;
use super::{
    identity::{self, Expected, LiveIdentity},
    ledger::{Ledger, SignedAdmission},
    profile,
    provider::{AttestationProvider, Evaluation, Policy},
    release_baseline::{
        Guard as ReleaseBaselineGuard, ReleaseBaselineAuthority, Scope as ReleaseBaselineScope,
    },
    slots::Slots,
};
use actr_protocol::{
    AIdCredential,
    app_profile::jcs,
    prost::Message,
    verifier::{
        check_proof,
        compute::{
            POLICY_VERSION, TICKET_DOMAIN,
            context::Context as Transcript,
            execution::{Challenge, Deployment, Grant, Launch, Registration},
            proofs::{CurrentResult, Possession, ResultClaims, challenge_input, verify_challenge},
            receipt::{Assessment, Permission},
            transport::{MAX_WIRE_BYTES, Request, Response, Scope},
        },
        decode_digest, hash_bytes, hash_json, now_ms,
    },
};
use anyhow::{Context as _, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::VerifyingKey;
use issuer::app_profile::AppProfiles;
use loran_asp::{
    protocol::{
        accelerator::Owner,
        authorization::DirectDeploymentApproval,
        local::{Release, SignedRelease},
    },
    store::{Store, runtime_projection},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

/// Local boot inputs. Never deserialize these from a launcher request.
pub struct Settings {
    /// Provisioned ASP audience, independent of the Realm authority.
    pub asp_audience: String,
    pub deployment: Deployment,
    pub authorization: DeploymentAuthorization,
    pub profile: Vec<u8>,
    pub policy: Policy,
    pub profiles: AppProfiles,
    pub allow_development_credentials: bool,
    pub provider: Arc<dyn AttestationProvider>,
    pub asp: Arc<Store>,
    pub identities: SqlitePool,
}

pub enum DeploymentAuthorization {
    Operator {
        operator: Box<VerifyingKey>,
        deployment_signature: [u8; 64],
        release: Box<SignedRelease>,
    },
    DirectTest {
        approval: Box<DirectDeploymentApproval>,
        bootstrap_profile_sha256: [u8; 32],
    },
}

impl DeploymentAuthorization {
    fn release(&self) -> &Release {
        match self {
            Self::Operator { release, .. } => &release.release,
            Self::DirectTest { approval, .. } => &approval.release,
        }
    }
}

impl Settings {
    fn approved_release(&self, now: u64) -> Result<&Release> {
        let release = self.authorization.release();
        match &self.authorization {
            DeploymentAuthorization::Operator {
                operator,
                deployment_signature,
                release,
            } => {
                checked(
                    self.deployment
                        .verify(operator.as_ref(), deployment_signature, now),
                )?;
                release.verify(
                    operator.as_ref(),
                    self.deployment.pool,
                    &self.asp_audience,
                    now,
                )?;
            }
            DeploymentAuthorization::DirectTest {
                approval,
                bootstrap_profile_sha256,
            } => {
                ensure!(
                    actr_protocol::uri::parse_realm_name(&self.deployment.realm)
                        .is_ok_and(|uri| uri.domain() == self.profiles.provider_id())
                        && *bootstrap_profile_sha256 != [0; 32]
                        && approval.deployment == self.deployment
                        && release.audience == self.asp_audience
                        && release.issued_ms <= now,
                    "unrelated direct Test authorization"
                );
                checked(approval.digest())?;
            }
        }
        Ok(release)
    }

    async fn approval_digest(&self) -> Result<[u8; 32]> {
        match &self.authorization {
            DeploymentAuthorization::Operator { release, .. } => {
                require_authority_pins(
                    self.asp.clone(),
                    self.deployment.clone(),
                    release.as_ref().clone(),
                )
                .await
            }
            DeploymentAuthorization::DirectTest { approval, .. } => {
                let asp = self.asp.clone();
                let approval = approval.clone();
                tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::task::spawn_blocking(move || {
                        asp.require_current_direct_test_approval(&approval)
                    }),
                )
                .await
                .context("authorization lookup timed out")??
                .context("authorization unavailable or revoked")
            }
        }
    }
}
struct Service {
    settings: Settings,
    release_baseline: Option<BaselineGate>,
    slots: Slots,
    ledger: Ledger,
    records: SqlitePool,
    scope: Scope,
    launcher: VerifyingKey,
    signer: VerifyingKey,
    active: Mutex<Option<Arc<Active>>>,
    appraisals: Semaphore,
    discovery: Semaphore,
}
// A configured baseline may be unavailable during startup. Keep enough
// signed scope to serve cleanup and to obtain the first valid snapshot later.
struct BaselineGate {
    authority: Arc<dyn ReleaseBaselineAuthority>,
    scope: ReleaseBaselineScope,
    guard: Mutex<Option<Arc<ReleaseBaselineGuard>>>,
}

impl BaselineGate {
    async fn guard(&self) -> Result<Arc<ReleaseBaselineGuard>> {
        let mut cached = self.guard.lock().await;
        if let Some(guard) = cached.as_ref() {
            return Ok(guard.clone());
        }
        let guard =
            Arc::new(ReleaseBaselineGuard::open(self.authority.clone(), self.scope.clone()).await?);
        *cached = Some(guard.clone());
        Ok(guard)
    }
}

struct Active {
    launch: Launch,
    registration: Registration,
    binds_reported_state: bool,
    owner: Owner,
    credential: Mutex<Vec<u8>>,
    seed: Transcript,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    launch: Launch,
    credential: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Begin {
    instance: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    instance: Uuid,
    challenge: Challenge,
    challenge_signature: String,
    actor_signature: String,
    credential: String,
    guest_signature: String,
    launcher_signature: String,
    frame: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    instance: Uuid,
    challenge: Challenge,
    id: [u8; 16],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct End {
    instance: Uuid,
}

fn raw_hex(s: &str) -> Result<Vec<u8>> {
    ensure!(!s.is_empty() && s.len() <= 131072, "invalid proof length");
    let b = hex::decode(s)?;
    ensure!(s == hex::encode(&b), "noncanonical proof");
    Ok(b)
}
fn key(raw: &[u8; 32]) -> Result<VerifyingKey> {
    let k = VerifyingKey::from_bytes(raw)?;
    ensure!(!k.is_weak(), "weak key");
    Ok(k)
}
fn checked<T>(r: std::result::Result<T, &'static str>) -> Result<T> {
    r.map_err(anyhow::Error::msg)
}
fn challenge(expiry: u64) -> Challenge {
    Challenge {
        id: rand::random(),
        nonce: rand::random(),
        expires_ms: expiry.min(now_ms() + 118_000),
    }
}
fn owner(d: &Deployment, l: &Launch) -> Owner {
    Owner {
        pool_id: d.pool,
        slot: 0,
        service_id: d.service,
        operation_id: l.operation,
        instance_id: l.instance,
        revision: l.revision,
        release_digest: d.archive,
    }
}

/// Construct a cleanup-only verifier when no release baseline is configured.
pub async fn router(settings: Settings) -> Result<Router> {
    router_inner(settings, None).await
}

/// Enforce an independently approved OS and tool baseline on every live grant.
/// An unavailable, revoked or changed approval fails closed for admission.
/// The authority must verify the release signature and current approval state.
/// Cleanup routes stay available when an approval cannot be confirmed.
pub async fn router_with_baseline(
    settings: Settings,
    authority: Arc<dyn ReleaseBaselineAuthority>,
) -> Result<Router> {
    router_inner(settings, Some(authority)).await
}

async fn router_inner(
    settings: Settings,
    authority: Option<Arc<dyn ReleaseBaselineAuthority>>,
) -> Result<Router> {
    let d = &settings.deployment;
    let now = now_ms();
    let p = &settings.policy;
    let digest = checked(d.digest())?;
    // A future issuance must not prevent cleanup of an already fenced launch.
    let r = settings.approved_release(now.max(settings.authorization.release().issued_ms))?;
    ensure!(
        authority.is_some()
            || !matches!(
                &settings.authorization,
                DeploymentAuthorization::DirectTest { .. }
            ),
        "direct deployment requires a release baseline"
    );
    ensure!(
        d.service == r.service_id
            && d.package_ref == r.package_ref
            && d.release == r.digest()?
            && d.realm
                .split_once('@')
                .is_some_and(|(_, host)| host == settings.profiles.provider_id())
            && r.public_only
            && r.policy == POLICY_VERSION
            && decode_digest(&r.package.service.sha256) == Some(d.archive)
            && decode_digest(&r.manifest_sha256) == Some(d.manifest)
            && decode_digest(&r.model_sha256) == Some(d.model)
            && decode_digest(&r.hardware_profile_sha256) == Some(d.hardware_profile)
            && hash_bytes(&settings.profile) == d.profile
            && p.realm == d.realm
            && p.pool_id == d.pool
            && p.service_id == d.service
            && p.profile_sequence == d.profile_sequence
            && p.deployment_digest == digest
            && p.release_digest == d.release
            && checked(p.profile.digest())? == d.hardware_profile
            && decode_digest(&p.profile.reference_digest) == Some(d.reference),
        "inconsistent operator scope"
    );
    let release_baseline = if let Some(authority) = authority {
        let scope = ReleaseBaselineScope {
            trust: match &settings.authorization {
                DeploymentAuthorization::Operator { .. } => {
                    anyhow::bail!("legacy operator provision trust is no longer supported");
                }
                DeploymentAuthorization::DirectTest {
                    bootstrap_profile_sha256,
                    ..
                } => super::release_baseline::TrustBinding::FreshAsp {
                    profile_sha256: *bootstrap_profile_sha256,
                },
            },
            inventory: d.inventory,
            reference: d.reference,
            launch: p.measurements.launch,
            boot: p.boot_digest,
        };
        let guard = ReleaseBaselineGuard::open(authority.clone(), scope.clone())
            .await
            .ok()
            .map(Arc::new);
        Some(BaselineGate {
            authority,
            scope,
            guard: Mutex::new(guard),
        })
    } else {
        None
    };
    // An unavailable or revoked authority must not prevent the verifier
    // from starting so it can fence and release an already allocated GPU.
    // Every non-cleanup request rechecks the current authority and Profile.
    if require_current_authority(&settings).await.is_err() {
        tracing::warn!("compute verifier started with cleanup operations only");
    }
    let slots = Slots::new(
        settings.asp.clone(),
        d.pool,
        d.service,
        &settings.profile,
        &r.package,
        d.device,
        digest,
    )?;
    let records = runtime_projection::admission_pool(&settings.asp).await?;
    let ledger = Ledger::open_authority(records.clone(), d.pool).await?;
    sqlx::raw_sql("CREATE TABLE IF NOT EXISTS compute_v1_request(
        launcher BLOB NOT NULL, nonce BLOB NOT NULL, expires INTEGER NOT NULL,
        PRIMARY KEY(launcher,nonce));
        CREATE TABLE IF NOT EXISTS compute_v1_registration(
        revision INTEGER PRIMARY KEY AUTOINCREMENT, instance TEXT NOT NULL UNIQUE, state BLOB NOT NULL);")
        .execute(&records).await?;
    let scope = Scope {
        realm: d.realm.clone(),
        audience: settings.profiles.provider_id().into(),
        identity: d.service.to_string(),
        role: "launcher".into(),
    };
    let s = Arc::new(Service {
        signer: key(&d.verifier)?,
        launcher: key(&d.launcher)?,
        slots,
        ledger,
        records,
        scope,
        settings,
        release_baseline,
        active: Mutex::new(None),
        appraisals: Semaphore::new(1),
        discovery: Semaphore::new(4),
    });
    // Fail before listening if the configured public key differs from the
    // one held by the Realm Signer.
    let _ = s
        .sign(&jcs(&json!(["actrium/verifier-boot/1", hex::encode(digest)])).into_bytes())
        .await?;
    Ok(Router::new()
        .route("/verifier/v1/compute/{op}", post(handle))
        .layer(DefaultBodyLimit::max(MAX_WIRE_BYTES - 1))
        .route(
            baseline_status::PATH,
            post(release_baseline_status).layer(DefaultBodyLimit::max(512)),
        )
        .with_state(s))
}
#[derive(Debug)]
struct SignerUnavailable;

impl std::fmt::Display for SignerUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signer unavailable")
    }
}

impl std::error::Error for SignerUnavailable {}

fn is_transient_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<SignerUnavailable>())
}

async fn handle(
    State(s): State<Arc<Service>>,
    Path(op): Path<String>,
    body: Bytes,
) -> Result<Vec<u8>, StatusCode> {
    match tokio::time::timeout(Duration::from_secs(112), s.exchange(&op, &body)).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) if is_transient_error(&e) => {
            tracing::warn!(reason=%e,"compute operation temporarily unavailable");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
        Ok(Err(e)) => {
            // Emit only contexts selected here, never peer data, vendor
            // diagnostics, credentials, SQL parameters or proof material.
            tracing::warn!(reason=%e,"denied compute operation");
            Err(StatusCode::FORBIDDEN)
        }
        Err(_) => Err(StatusCode::GATEWAY_TIMEOUT),
    }
}
async fn release_baseline_status(
    State(s): State<Arc<Service>>,
    Json(request): Json<baseline_status::Request>,
) -> Result<Json<baseline_status::Response>, StatusCode> {
    let _permit = s
        .discovery
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match tokio::time::timeout(Duration::from_secs(4), s.discovery_status(&request)).await {
        Ok(Ok(status)) => Ok(Json(status)),
        Ok(Err(e)) if is_transient_error(&e) => Err(StatusCode::SERVICE_UNAVAILABLE),
        Ok(Err(_)) => Err(StatusCode::FORBIDDEN),
        Err(_) => Err(StatusCode::GATEWAY_TIMEOUT),
    }
}

async fn require_authority_pins(
    store: Arc<Store>,
    deployment: Deployment,
    release: SignedRelease,
) -> Result<[u8; 32]> {
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || store.current_authority_digest(&deployment, &release)),
    )
    .await
    .context("authorization lookup timed out")??
    .context("authorization unavailable or revoked")
}

async fn require_current_authority(settings: &Settings) -> Result<()> {
    settings.approval_digest().await?;
    let deployment = &settings.deployment;
    let approved_profile = profile::verified(
        &settings.identities,
        &settings.profile,
        deployment,
        &settings.profiles,
    )
    .await?;
    settings.approved_release(now_ms())?.verify_selection(
        approved_profile
            .selection
            .as_ref()
            .context("missing protected package selection")?,
    )?;
    // Profile verification can perform network I/O. Re-read the independent
    // version state before treating the whole observation as current.
    settings.approval_digest().await.map(|_| ())
}

fn requires_current_authority(op: &str) -> bool {
    !matches!(
        op,
        "revoke" | "fence-generation" | "release" | "quarantine" | "invalidate"
    )
}

impl Service {
    fn deployment(&self) -> &Deployment {
        &self.settings.deployment
    }
    async fn sign(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        let d = self.deployment();
        let signature = self
            .settings
            .profiles
            .sign_verifier_assurance(&d.realm, &d.verifier, bytes)
            .await
            .map_err(|_| anyhow::Error::new(SignerUnavailable))?
            .context("Realm key changed")?;
        check_proof(&self.signer, bytes, &signature)
            .map_err(|_| anyhow::anyhow!("Signer reply invalid"))?;
        Ok(signature)
    }
    async fn discovery_status(
        &self,
        request: &baseline_status::Request,
    ) -> Result<baseline_status::Response> {
        self.authority_deadline(None).await?;
        let authority_digest = self.settings.approval_digest().await?;
        let guard = self
            .release_guard(None)
            .await?
            .context("no release approval")?;
        let commitment = guard.commitment();
        let deadline = guard
            .discovery_deadline(&self.records, self.deployment().service, &request.receipt)
            .await?;
        let input = baseline_status::input(
            &self.deployment().realm,
            request,
            commitment,
            &authority_digest,
            deadline,
        );
        let signature = self.sign(&input).await?;
        ensure!(
            guard
                .discovery_deadline(&self.records, self.deployment().service, &request.receipt)
                .await?
                >= deadline,
            "approval changed during status signing"
        );
        ensure!(
            self.authority_deadline(None).await? >= deadline,
            "authorization shortened during status signing"
        );
        ensure!(
            self.settings.approval_digest().await? == authority_digest,
            "authorization changed during status signing"
        );
        Ok(baseline_status::Response {
            deadline_ms: deadline,
            authority_digest,
            signature: hex::encode(signature),
        })
    }

    async fn exchange(&self, op: &str, body: &[u8]) -> Result<Vec<u8>> {
        let q = checked(Request::verify(
            body,
            &self.scope,
            op,
            &self.launcher,
            now_ms(),
        ))
        .context("request authentication")?;
        let d = self.deployment();
        // A committed request is never replayable, even across process restarts.
        sqlx::query("INSERT INTO compute_v1_request(launcher,nonce,expires) VALUES(?,?,?)")
            .bind(d.launcher.as_slice())
            .bind(q.nonce().as_slice())
            .bind(i64::try_from(q.expires_ms())?)
            .execute(&self.records)
            .await
            .context("control replay or persistent state unavailable")?;
        ensure!(now_ms() < q.expires_ms(), "expired request");
        // Cleanup remains available even if the independent authority or the
        // live profile is revoked or unreachable.
        if requires_current_authority(op) {
            let active = self.active.lock().await.clone();
            self.authority_deadline(active.as_deref()).await?;
        }
        let payload = q.payload();
        let result = match op {
            "acquire" | "status" | "revoke" | "fence-generation" | "release" | "quarantine" => {
                ensure!(
                    !matches!(
                        &self.settings.authorization,
                        DeploymentAuthorization::DirectTest { .. }
                    ) || op == "status",
                    "GPU slot allocation and reclamation are owned by ASP"
                );
                let observation = self
                    .slots
                    .handle(op, payload)
                    .await
                    .context("accelerator transition refused")?;
                let signing = async { self.sign(&observation.signing_input()?).await }.await;
                let sig = match signing {
                    Ok(signature) => signature,
                    Err(error) => {
                        self.slots
                            .quarantine_unanswered(op, payload, &json!({"observation":observation}))
                            .await?;
                        return Err(error);
                    }
                };
                json!({"observation":observation,"signature":hex::encode(sig)})
            }
            "registration" => {
                self.register(
                    serde_json::from_value(payload.clone()).context("registration syntax")?,
                )
                .await?
            }
            "challenge" => {
                self.issue(serde_json::from_value(payload.clone()).context("challenge syntax")?)
                    .await?
            }
            "evidence" => {
                self.appraise(serde_json::from_value(payload.clone()).context("evidence syntax")?)
                    .await?
            }
            "current" | "ready" | "receipt" => {
                self.lookup(
                    op,
                    serde_json::from_value(payload.clone()).context("lookup syntax")?,
                )
                .await?
            }
            "invalidate" => {
                let end: End =
                    serde_json::from_value(payload.clone()).context("invalidation syntax")?;
                let mut table = self.active.lock().await;
                let a = table
                    .as_deref()
                    .filter(|a| a.launch.instance == end.instance)
                    .context("unknown launch")?;
                self.ledger
                    .invalidate(&a.seed, now_ms())
                    .await
                    .context("retirement failed")?;
                *table = None;
                json!({"ok":true})
            }
            _ => bail!("unsupported request"),
        };
        let response = async {
            if requires_current_authority(op) {
                let active = self.active.lock().await.clone();
                self.authority_deadline(active.as_deref()).await?;
            }
            let response = checked(Response::new(
                &q,
                &self.signer,
                now_ms(),
                q.expires_ms(),
                result.clone(),
            ))?;
            let sig = self.sign(&response.sign_input()).await?;
            if requires_current_authority(op) {
                let active = self.active.lock().await.clone();
                self.authority_deadline(active.as_deref()).await?;
            }
            ensure!(now_ms() < q.expires_ms(), "expired request");
            checked(response.encode(&sig))
        }
        .await;
        if response.is_err() {
            self.slots
                .quarantine_unanswered(op, payload, &result)
                .await?;
        }
        response
    }

    async fn identity(&self, launch: &Launch, credential: &[u8]) -> Result<LiveIdentity> {
        let d = self.deployment();
        let profile = profile::verified(
            &self.settings.identities,
            &self.settings.profile,
            d,
            &self.settings.profiles,
        )
        .await
        .context("live profile")?;
        let kid = AIdCredential::decode(credential)
            .context("credential format")?
            .key_id;
        let issuer = profile.issuer_key(kid).context("unrecognized issuer")?;
        let mut public = [0u8; 32];
        ensure!(
            STANDARD
                .decode_slice(&issuer.public_key, &mut public)
                .map_err(|_| anyhow::anyhow!("issuer key"))?
                == 32,
            "issuer size"
        );
        let issuer = key(&public)?;
        identity::authenticate(
            &self.settings.identities,
            credential,
            &Expected {
                profile: &profile,
                provider: self.settings.profiles.provider_id(),
                issuer: &issuer,
                actor_id: &launch.actor,
                package_ref: &d.package_ref,
                archive_sha256: d.archive,
                manifest_sha256: d.manifest,
                allow_public_development: self.settings.allow_development_credentials,
            },
        )
        .await
        .context("registered managed identity")
    }
    async fn register(&self, request: Register) -> Result<Value> {
        let d = self.deployment();
        self.authority_deadline(None).await?;
        let l = request.launch;
        let digest = checked(l.digest(d))?;
        let credential = raw_hex(&request.credential)?;
        let live = self.identity(&l, &credential).await?;
        let mut table = self.active.lock().await;
        let owner = owner(d, &l);
        let lease = self
            .slots
            .current(&owner, l.generation)
            .await
            .context("live generation")?;
        let expiry = live.expires_at_ms.min(lease.expires_at_ms);
        let binds_reported_state = live.current_state.is_some();
        let (revision, state) = match &live.current_state {
            Some(s) => (s.revision, s.actr_state_digest.as_ref().try_into()?),
            None => {
                let state = hash_json(
                    "actrium/compute-registration/1",
                    json!([
                        &live.actor_id,
                        &live.principal_id,
                        hex::encode(live.public_key.as_bytes()),
                        live.development,
                        hex::encode(digest),
                        hex::encode(d.archive),
                        hex::encode(d.manifest),
                        hex::encode(d.profile),
                        hex::encode(d.inventory),
                    ]),
                );
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO compute_v1_registration(instance,state) VALUES(?,?)
                         ON CONFLICT(instance) DO UPDATE SET state=excluded.state
                         WHERE compute_v1_registration.state=excluded.state
                         RETURNING revision",
                )
                .bind(l.instance.to_string())
                .bind(state.as_slice())
                .fetch_one(&self.records)
                .await
                .context("conflicting launch registration")?;
                (u64::try_from(id)?, state)
            }
        };
        let registration = Registration {
            principal: live.principal_id,
            actor_key: live.public_key.to_bytes(),
            state,
            revision,
            policy: self.settings.policy.digest(),
        };
        let seed = checked(challenge(expiry).context(d, &l, &registration))?;
        self.ledger
            .register(&seed, lease.expires_at_ms, now_ms())
            .await
            .context("launch registration declined")?;
        let value = json!(registration);
        *table = Some(Arc::new(Active {
            launch: l,
            registration,
            binds_reported_state,
            owner,
            credential: Mutex::new(credential),
            seed,
        }));
        Ok(value)
    }
    async fn active(&self, id: Uuid) -> Result<Arc<Active>> {
        self.active
            .lock()
            .await
            .clone()
            .filter(|a| a.launch.instance == id)
            .context("unregistered instance")
    }
    async fn release_guard(
        &self,
        active: Option<&Active>,
    ) -> Result<Option<Arc<ReleaseBaselineGuard>>> {
        let Some(gate) = &self.release_baseline else {
            return Ok(None);
        };
        match gate.guard().await {
            Ok(guard) => Ok(Some(guard)),
            Err(error) => {
                if let Some(active) = active {
                    self.ledger
                        .invalidate(&active.seed, now_ms())
                        .await
                        .context("release baseline invalidation failed")?;
                }
                Err(error).context("release baseline unavailable")
            }
        }
    }

    /// Recheck both independent operator authorization and the release baseline.
    /// Retire the launch when either current source is unavailable or revoked.
    async fn authority_deadline(&self, active: Option<&Active>) -> Result<u64> {
        if require_current_authority(&self.settings).await.is_err() {
            if let Some(active) = active {
                self.ledger
                    .invalidate(&active.seed, now_ms())
                    .await
                    .context("authorization invalidation failed")?;
            }
            bail!("authorization unavailable or revoked");
        }
        let Some(guard) = self.release_guard(active).await? else {
            if let Some(active) = active {
                self.ledger
                    .invalidate(&active.seed, now_ms())
                    .await
                    .context("release baseline invalidation failed")?;
            }
            bail!("release baseline is not configured");
        };
        let deadline = guard
            .enforce(&self.ledger, active.map(|active| &active.seed))
            .await?;
        if self.settings.approval_digest().await.is_err() {
            if let Some(active) = active {
                self.ledger
                    .invalidate(&active.seed, now_ms())
                    .await
                    .context("authorization invalidation failed")?;
            }
            bail!("authorization unavailable or revoked");
        }
        if now_ms() >= deadline {
            if let Some(active) = active {
                self.ledger
                    .invalidate(&active.seed, now_ms())
                    .await
                    .context("release baseline invalidation failed")?;
            }
            bail!("release baseline status expired");
        }
        Ok(deadline)
    }

    /// Sample the authorized assignment on each read. The SQL ledger protects
    /// against stale completions, even across an appraisal or Signer call.
    async fn check(&self, a: &Active, fresh: Option<&[u8]>) -> Result<(LiveIdentity, u64)> {
        self.authority_deadline(Some(a)).await?;
        let mut saved = a.credential.lock().await;
        let live = self.identity(&a.launch, fresh.unwrap_or(&saved)).await?;
        ensure!(
            live.public_key.as_bytes() == &a.registration.actor_key
                && live.principal_id == a.registration.principal
                && (!a.binds_reported_state
                    || live
                        .current_state
                        .as_ref()
                        .is_none_or(|v| v == &a.seed.subject)),
            "identity changed"
        );
        let slot = self
            .slots
            .current(&a.owner, a.launch.generation)
            .await
            .context("slot fenced")?;
        let expires = slot.expires_at_ms;
        self.ledger
            .heartbeat(&a.seed, expires, now_ms())
            .await
            .context("stale assignment")?;
        let until = expires.min(live.expires_at_ms);
        if let Some(raw) = fresh {
            *saved = raw.to_vec();
        }
        Ok((live, until))
    }
    fn caller(&self) -> [u8; 32] {
        hash_bytes(&self.deployment().launcher)
    }
    async fn issue(&self, request: Begin) -> Result<Value> {
        let a = self.active(request.instance).await?;
        let (_, expires) = self.check(&a, None).await?;
        let challenge = challenge(expires);
        let ctx = checked(challenge.context(self.deployment(), &a.launch, &a.registration))?;
        self.ledger
            .issue(&ctx, self.caller(), now_ms())
            .await
            .context("challenge refused")?;
        let signature = self
            .sign(&checked(challenge_input(&ctx, now_ms()))?)
            .await?;
        Ok(json!({"challenge":challenge,"signature":hex::encode(signature)}))
    }
    async fn lookup(&self, op: &str, q: Lookup) -> Result<Value> {
        let a = self.active(q.instance).await?;
        ensure!(q.id == q.challenge.id, "result identifier");
        let ctx = checked(
            q.challenge
                .context(self.deployment(), &a.launch, &a.registration),
        )?;
        let (_, until) = self.check(&a, None).await?;
        if op == "receipt" {
            let (current, projection) = self
                .ledger
                .recover_receipt(&ctx, self.caller(), now_ms())
                .await?;
            let mut audit = actr_protocol::signed_json::parse(&projection)?;
            let mut grant: Grant = serde_json::from_value(audit["grant"].take())?;
            ensure!(
                audit["context"] == json!(checked(ctx.fields())?)
                    && grant.challenge == q.challenge
                    && current.id == q.id
                    && current.deadline_ms <= until,
                "receipt binding changed"
            );
            checked(
                grant
                    .receipt(&checked(grant.signature_bytes())?)
                    .verify_default(
                        &ctx,
                        &current,
                        self.deployment().hardware_profile,
                        &self.signer,
                        now_ms(),
                    ),
            )?;
            grant.current = current;
            return Ok(serde_json::to_value(grant)?);
        }
        let current = self
            .ledger
            .current(&ctx, now_ms())
            .await
            .context("inactive result")?;
        ensure!(
            q.id == current.id && current.deadline_ms <= until,
            "grant superseded"
        );
        if op == "ready" {
            self.ledger
                .mark_ready(&ctx, q.id, now_ms())
                .await
                .context("readiness refused")?;
            return Ok(json!({"ok":true}));
        }
        Ok(json!(current))
    }
    async fn appraise(&self, q: Evidence) -> Result<Value> {
        let _single = self.appraisals.try_acquire().context("appraisal busy")?;
        let d = self.deployment();
        let a = self.active(q.instance).await?;
        let ctx = checked(q.challenge.context(d, &a.launch, &a.registration))?;
        let challenge = checked(verify_challenge(
            &ctx,
            jcs(&json!(checked(ctx.fields())?)).as_bytes(),
            &self.signer,
            &raw_hex(&q.challenge_signature)?,
            now_ms(),
        ))?;
        let pending = self
            .ledger
            .consume(&ctx, self.caller(), now_ms())
            .await
            .context("stale or replayed challenge")?;
        let credential = raw_hex(&q.credential)?;
        let (live, _) = self.check(&a, Some(&credential)).await?;
        live.verify_possession(
            &challenge,
            &raw_hex(&q.actor_signature)?,
            a.binds_reported_state,
        )
        .context("managed Actr proof")?;
        checked(challenge.verify(
            Possession::Guest {
                guest_sign: a.launch.guest_sign,
                agreement_key: a.launch.guest_dh,
            },
            &key(&a.launch.guest_sign)?,
            &raw_hex(&q.guest_signature)?,
            now_ms(),
        ))
        .context("Guest possession")?;
        let frame = STANDARD.decode(&q.frame).context("frame encoding")?;
        ensure!(STANDARD.encode(&frame) == q.frame, "noncanonical evidence");
        let evidence_digest = hash_bytes(&frame);
        checked(challenge.verify(
            Possession::Launcher { evidence_digest },
            &self.launcher,
            &raw_hex(&q.launcher_signature)?,
            now_ms(),
        ))?;
        let release = self.settings.approved_release(now_ms())?;
        let mut evaluated = self
            .settings
            .policy
            .evaluate_approved(
                Some(self.settings.provider.as_ref()),
                release,
                &ctx,
                &frame,
                evidence_digest,
            )
            .await
            .inspect_err(|error| tracing::warn!(reason = %error, "Hardware appraisal failed"))?;
        ensure!(evaluated.permission == Permission::Allow, "not authorized");
        let hardware_findings = evaluated.findings_digest;
        let baseline = self.release_guard(Some(&a)).await?;
        if let Some(baseline) = &baseline {
            evaluated.findings_digest = baseline.bind_findings(evaluated.findings_digest);
        }
        let (live, _) = self.check(&a, None).await?;
        let prior = self.slots.current(&a.owner, a.launch.generation).await?;
        self.ledger
            .recheck(&pending, &ctx, now_ms())
            .await
            .context("stale approval")?;
        let assessment = Assessment {
            permission: evaluated.permission,
            policy_version: POLICY_VERSION.into(),
            tcb: evaluated.facts.tcb,
            advisories: evaluated.facts.advisories.clone(),
            warnings: evaluated.warnings.clone(),
            coverage: evaluated.facts.coverage,
            profile_digest: evaluated.facts.profile_digest,
            findings_digest: evaluated.findings_digest,
            previous: pending.previous,
            admission: None,
        };
        let assessment_digest = checked(assessment.digest())?;
        let checked_until = self.authority_deadline(Some(&a)).await?;
        let authority_digest = self.settings.approval_digest().await?;
        let release_audit = baseline
            .as_ref()
            .map(|baseline| baseline.audit(hardware_findings, assessment_digest, checked_until));
        let issued_at_ms = now_ms();
        let until = live
            .expires_at_ms
            .min(evaluated.expires_ms)
            .min(issued_at_ms.saturating_add(600_000));
        let claims = ResultClaims {
            id: q.challenge.id,
            revocation_generation: a.launch.generation,
            issued_at_ms,
            not_after_ms: until,
            evidence_digest,
            assessment_digest,
        };
        let signature = hex::encode(self.sign(&checked(claims.signing_input(&ctx))?).await?);
        let mut projection = projection(d, &a, &ctx, &claims, &assessment, &evaluated)?;
        if let (Some(audit), Some(syd_policy)) =
            (release_audit.as_ref(), a.launch.closed_network_syd_policy)
        {
            projection["closed_oci_network"] =
                json!([hex::encode(audit.statement_sha256), hex::encode(syd_policy),]);
        }
        projection["reporter_bound"] = json!(a.binds_reported_state);
        projection["release_digest"] = json!(hex::encode(d.release));
        projection["manifest_digest"] = json!(hex::encode(d.manifest));
        projection["authority_digest"] = json!(hex::encode(authority_digest));
        if self.release_baseline.is_some()
            && let Some(capture) = a.launch.guest_log_capture
        {
            projection["guest_log_capture"] = json!(capture);
        }
        let ticket_sig = hex::encode(self.sign(jcs(&projection).as_bytes()).await?);
        let ticket = json!({"claims":projection,"signature":ticket_sig});
        let (current_identity, _) = self.check(&a, None).await?;
        ensure!(
            current_identity.expires_at_ms >= until,
            "identity authorization shortened"
        );
        ensure!(
            self.settings.approval_digest().await? == authority_digest,
            "authority changed during admission signing"
        );
        let current = CurrentResult {
            id: claims.id,
            revocation_generation: claims.revocation_generation,
            deadline_ms: claims.not_after_ms,
        };
        let grant = Grant {
            challenge: q.challenge,
            claims,
            assessment,
            current,
            signature,
            ticket,
        };
        checked(
            grant
                .receipt(&checked(grant.signature_bytes())?)
                .verify_default(&ctx, &current, d.hardware_profile, &self.signer, now_ms()),
        )?;
        // Keep signed projections for independent audit, never raw evidence,
        // credential bytes, identifiers from device certificates or private keys.
        let value = serde_json::to_value(grant)?;
        let audit = jcs(&json!({"context":checked(ctx.fields())?,"grant":value}));
        self.ledger
            .commit_authority(
                pending,
                &ctx,
                now_ms(),
                SignedAdmission {
                    claims: &claims,
                    baseline: release_audit.as_ref(),
                    receipt: audit.as_bytes(),
                },
                prior,
            )
            .await
            .context("grant publication refused")?;
        ensure!(
            self.ledger.current(&ctx, now_ms()).await? == current,
            "published grant changed"
        );
        Ok(value)
    }
}

fn projection(
    d: &Deployment,
    a: &Active,
    ctx: &Transcript,
    claims: &ResultClaims,
    assessment: &Assessment,
    e: &Evaluation,
) -> Result<Value> {
    let fields = checked(ctx.fields())?;
    let binding = checked(actr_protocol::verifier::compute::Binding::parse(&fields))?;
    let id = hex::encode(claims.id);
    let f = &e.facts;
    let mut value = json!({
        "domain":TICKET_DOMAIN,"id":id,"lease":id,"context":hex::encode(binding.context),
        "instance":a.launch.instance,"epoch":a.launch.generation,
        "purpose":ctx.purpose.as_str(),"audience":ctx.audience,"subject":a.launch.actor,
        "principal":a.registration.principal,"state":hex::encode(a.registration.state),
        "policy":hex::encode(a.registration.policy),"deployment":hex::encode(a.launch.deployment),
        "launch":hex::encode(ctx.launch_digest),"reference":hex::encode(d.reference),
        "model_digest":hex::encode(d.model),"profile":hex::encode(d.profile),
        "archive_digest":hex::encode(d.archive),"recipient":hex::encode(ctx.recipient_key_digest),
        "channel":hex::encode(ctx.channel_digest),"scope":hex::encode(ctx.scope_digest()),
        "guest_sign":hex::encode(a.launch.guest_sign),"guest_dh":hex::encode(a.launch.guest_dh)
    });
    let findings = json!({
        "evidence":hex::encode(claims.evidence_digest),"issued":claims.issued_at_ms,"expires":claims.not_after_ms,
        "admission":assessment.admission.map(hex::encode),"previous":assessment.previous.map(hex::encode),
        "decision":assessment.permission,"policy_version":assessment.policy_version,"model_visibility":"public","private_release":false,
        "attachment":f.coverage.attachment,"gpu":"success","tcb":f.tcb.as_str(),"events":f.boot_events,
        "advisories":f.advisories,"warnings":e.warnings,"gpu_expiry_exception":f.accelerator_collateral_expires_ms.is_none(),
        "findings":hex::encode(e.findings_digest),"cpu_collateral_expires":f.cpu_collateral_expires_ms,
        "gpu_collateral_expires":f.accelerator_collateral_expires_ms,"gpu_ocsp_verified":f.accelerator_revocation_checked
    });
    value
        .as_object_mut()
        .unwrap()
        .extend(findings.as_object().unwrap().clone());
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_cleanup_can_bypass_the_current_authority() {
        for op in [
            "revoke",
            "fence-generation",
            "release",
            "quarantine",
            "invalidate",
        ] {
            assert!(!requires_current_authority(op), "cleanup {op} was blocked");
        }
        for op in [
            "acquire",
            "status",
            "registration",
            "challenge",
            "evidence",
            "current",
            "receipt",
            "ready",
            "unknown",
            "Release",
        ] {
            assert!(
                requires_current_authority(op),
                "operation {op} bypassed the authority"
            );
        }
    }

    fn authority_inputs() -> (Deployment, SignedRelease) {
        use ed25519_dalek::SigningKey;
        use loran_asp::protocol::{Artifact, Package, Resources, local::Release};

        let publisher = SigningKey::from_bytes(&[20; 32]).verifying_key().to_bytes();
        let pool = Uuid::new_v4();
        let service = Uuid::new_v4();
        let release = Release {
            audience: "asp.example".into(),
            pool_id: pool,
            service_id: service,
            package_ref: "model".into(),
            issued_ms: now_ms().saturating_sub(1),
            generation: 4,
            policy: POLICY_VERSION.into(),
            public_only: true,
            guest_log: false,
            package: Package {
                name: "demo".into(),
                profile: "actr.container/1".into(),
                front: None,
                publisher_id: None,
                service: Artifact {
                    public_key: STANDARD.encode(publisher),
                    key_id: actr_pack::compute_key_id(&publisher),
                    actor_type: "example.org/model@1.0.0".into(),
                    sha256: hex::encode([4; 32]),
                },
            },
            size: 50,
            resources: Resources {
                cpu_millis: 1,
                memory_bytes: 1,
                storage_bytes: 100,
            },
            manifest_sha256: hex::encode([6; 32]),
            oci_sha256: hex::encode([7; 32]),
            rpc_sha256: hex::encode([9; 32]),
            model_sha256: hex::encode([8; 32]),
            hardware_profile_sha256: hex::encode([15; 32]),
        };
        let operator = SigningKey::from_bytes(&[19; 32]);
        let signed = release.sign(&operator).unwrap();
        let key = |seed| {
            SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .to_bytes()
        };
        let deployment = Deployment {
            realm: "sample@test.example".into(),
            service,
            pool,
            profile: [5; 32],
            profile_sequence: 1,
            package_ref: "model".into(),
            archive: [4; 32],
            release: signed.release.digest().unwrap(),
            manifest: [6; 32],
            model: [8; 32],
            guest: [13; 32],
            reference: [14; 32],
            hardware_profile: [15; 32],
            inventory: [16; 32],
            device: [17; 32],
            launcher: key(18),
            verifier: key(21),
            generation: 7,
        };
        (deployment, signed)
    }

    #[tokio::test]
    async fn independent_authorization_denies_missing_stale_or_revoked_pins() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&dir.path().join("asp.db"))?);
        let (deployment, release) = authority_inputs();
        // A missing external state file is unavailable, even with valid signatures.
        assert!(
            require_authority_pins(store.clone(), deployment.clone(), release.clone())
                .await
                .is_err()
        );
        store.install_test_authority(&deployment, &release)?;
        require_authority_pins(store.clone(), deployment.clone(), release.clone()).await?;
        let mut stale = deployment.clone();
        stale.generation -= 1;
        assert!(
            require_authority_pins(store.clone(), stale, release.clone())
                .await
                .is_err()
        );
        let mut replaced = deployment.clone();
        replaced.inventory[0] ^= 1;
        assert!(
            require_authority_pins(store.clone(), replaced, release.clone())
                .await
                .is_err()
        );
        let mut old_release = release.clone();
        old_release.release.generation -= 1;
        assert!(
            require_authority_pins(store.clone(), deployment.clone(), old_release)
                .await
                .is_err()
        );
        store.revoke_test_authority(deployment.service)?;
        assert!(
            require_authority_pins(store.clone(), deployment.clone(), release.clone())
                .await
                .is_err()
        );
        // Restart drops the test authority. No cached allow survives the loss.
        drop(store);
        let restarted = Arc::new(Store::open(&dir.path().join("asp.db"))?);
        assert!(
            require_authority_pins(restarted, deployment, release)
                .await
                .is_err()
        );
        Ok(())
    }

    #[derive(Debug)]
    struct NeverAppraise;

    #[async_trait::async_trait]
    impl AttestationProvider for NeverAppraise {
        async fn appraise(
            &self,
            _: super::super::provider::AppraiseRequest<'_>,
        ) -> std::result::Result<
            super::super::provider::HardwareFacts,
            super::super::provider::ProviderError,
        > {
            panic!("revoked authorization dispatched hardware appraisal")
        }
    }

    async fn call_control(
        app: &Router,
        scope: &Scope,
        launcher: &ed25519_dalek::SigningKey,
        op: &str,
        payload: Value,
        nonce: u8,
    ) -> Result<StatusCode> {
        use axum::{body::Body, http::Request as HttpRequest};
        use ed25519_dalek::Signer as _;
        use tower::ServiceExt;

        let now = now_ms();
        let packet = checked(Request::new(
            scope,
            op,
            &launcher.verifying_key(),
            [nonce; 32],
            now,
            now + 10_000,
            payload,
        ))?;
        let signature = launcher.sign(&packet.sign_input());
        let body = checked(packet.encode(&signature.to_bytes()))?;
        Ok(app
            .clone()
            .oneshot(
                HttpRequest::post(format!("/verifier/v1/compute/{op}")).body(Body::from(body))?,
            )
            .await?
            .status())
    }

    #[tokio::test]
    async fn revoked_authority_restart_denies_admission_but_allows_cleanup() -> Result<()> {
        use actr_protocol::verifier::compute::evidence::EvidenceProfile;
        use ed25519_dalek::{Signer as _, SigningKey};
        use issuer::{app_profile::ProviderEndpoints, signer_client_wrapper::SignerClientWrapper};
        use loran_asp::store::accelerator::{self, State};
        use nonce_auth::storage::MemoryStorage;
        use signer::{
            GrpcClientConfig, KeyEncryptor, KeyStorage, SignerServiceConfig, create_grpc_service,
        };
        use sqlx::{Connection, SqliteConnection, sqlite::SqlitePoolOptions};

        let dir = tempfile::tempdir()?;
        let signer_config = SignerServiceConfig::default();
        let signer_storage = KeyStorage::from_config(
            &signer_config.storage,
            KeyEncryptor::no_encryption(),
            dir.path(),
        )
        .await?;
        let shared_key = "test-compute-authority-shared-key";
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        drop(listener);
        let task = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(create_grpc_service(
                    signer_storage,
                    MemoryStorage::new(),
                    shared_key.into(),
                ))
                .serve(address)
                .await
        });
        let signer = SignerClientWrapper::new(GrpcClientConfig {
            endpoint: format!("http://{address}"),
            loran_shared_key: shared_key.into(),
            timeout_seconds: 2,
            enable_tls: false,
            tls_domain: None,
            ca_cert: None,
            client_cert: None,
            client_key: None,
        });
        let (mut deployment, initial_release) = authority_inputs();
        let signer_name = format!("realm-verifier:{}", deployment.realm);
        let mut verifier = None;
        for _ in 0..50 {
            if let Ok((_, key)) = signer.ensure_named_key(&signer_name).await {
                verifier = Some(key);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        deployment.verifier = verifier.context("test Signer did not start")?;
        let evidence_profile = EvidenceProfile {
            infrastructure: "example/cpu-accelerator".into(),
            cpu_provider: "example/tee".into(),
            cpu_format: "dcap/tdx-quote/1".into(),
            boot_format: "edk2/ccel-sha384/1".into(),
            accelerator_provider: "example/accelerator".into(),
            accelerator_format: "example/report/1".into(),
            accelerator_count: 1,
            reference_digest: hex::encode(deployment.reference),
        };
        deployment.hardware_profile = checked(evidence_profile.digest())?;
        let mut release = initial_release.release;
        release.hardware_profile_sha256 = hex::encode(deployment.hardware_profile);
        let operator = SigningKey::from_bytes(&[19; 32]);
        let signed_release = release.sign(&operator)?;
        deployment.release = signed_release.release.digest()?;
        let profile = json!({"app":{"name":deployment.realm}})
            .to_string()
            .into_bytes();
        deployment.profile = hash_bytes(&profile);
        let deployment_digest = checked(deployment.digest())?;
        let policy = Policy {
            pool_id: deployment.pool,
            realm: deployment.realm.clone(),
            service_id: deployment.service,
            profile_sequence: deployment.profile_sequence,
            deployment_digest,
            release_digest: deployment.release,
            profile: evidence_profile,
            measurements: super::super::provider::Measurements {
                launch: [31; 32],
                device: deployment.device,
                model: "fixture".into(),
                driver: "fixture".into(),
                firmware: "fixture".into(),
            },
            boot_digest: [32; 32],
            allow_unknown_accelerator_expiry: false,
        };
        let owner = Owner {
            pool_id: deployment.pool,
            service_id: deployment.service,
            operation_id: Uuid::new_v4(),
            instance_id: Uuid::new_v4(),
            revision: 1,
            slot: 0,
            release_digest: deployment.archive,
        };
        let asp_path = dir.path().join("asp.db");
        let store = Arc::new(Store::open(&asp_path)?);
        let mut db = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(&asp_path),
        )
        .await?;
        let package = serde_json::to_value(&signed_release.release.package)?;
        let capacity = json!({"backend":"vm","profiles":["actr.container/1"],"architecture":"x86_64",
            "cpu_millis":1000,"memory_bytes":1024,"storage_bytes":1024});
        let profile_document = String::from_utf8(profile.clone())?;
        let service = json!({
            "id":owner.service_id,"pool_id":owner.pool_id,"name":"demo","package":package,
            "state":"pending","revision":owner.revision,"realm":deployment.realm,
            "application":{"signed_profile":profile_document},
            "deployment":{"package":package,"realm":deployment.realm,"realm_profile":profile_document,
                "issuer":"","signaling":"","ice_urls":[],"service_href":"","open_join":false,"generate_peer_acl":true,
                "profile_sequence":deployment.profile_sequence,"cpu_millis":1000,"memory_bytes":1024,"storage_bytes":1024}
        });
        let operation = json!({"id":owner.operation_id,"service_id":owner.service_id,"revision":owner.revision,
            "action":"start","phase":"running","detail":"","needs_realm":false,"claimed":true});
        sqlx::query("INSERT INTO pools VALUES (?,'test','certificate',1,?,?)")
            .bind(owner.pool_id.to_string())
            .bind(capacity.to_string())
            .bind(i64::try_from(now_ms() / 1000)?)
            .execute(&mut db)
            .await?;
        sqlx::query("INSERT INTO services VALUES (?,?)")
            .bind(owner.service_id.to_string())
            .bind(service.to_string())
            .execute(&mut db)
            .await?;
        sqlx::query("INSERT INTO operations VALUES (?,?,?,NULL)")
            .bind(owner.operation_id.to_string())
            .bind(owner.service_id.to_string())
            .bind(operation.to_string())
            .execute(&mut db)
            .await?;
        let lease = accelerator::acquire(&store, owner, now_ms(), 60_000)?;
        let ledger = Ledger::open_authority(
            runtime_projection::admission_pool(&store).await?,
            owner.pool_id,
        )
        .await?;
        let transcript = Transcript {
            challenge_id: [61; 16],
            nonce: [62; 32],
            realm: deployment.realm.clone(),
            subject: actr_protocol::verifier::ActrStateRef {
                actr_id: format!("2af01.{}", deployment.realm),
                principal_id: actr_protocol::verifier::principal_id(&deployment.realm, "member"),
                revision: 1,
                actr_state_digest: vec![63; 32].into(),
            },
            actr_key_digest: [64; 32],
            instance_id: owner.instance_id,
            service_id: owner.service_id,
            deployment_revision: owner.revision,
            lease_generation: lease.generation,
            profile_sequence: deployment.profile_sequence,
            policy_digest: policy.digest(),
            deployment_digest,
            reference_digest: deployment.reference,
            launch_digest: [65; 32],
            audience: "launcher.test".into(),
            purpose: actr_protocol::verifier::compute::context::Purpose::RuntimeAdmission,
            model_digest: deployment.model,
            archive_digest: deployment.archive,
            recipient_key_digest: [66; 32],
            channel_digest: [67; 32],
            expires_at_ms: lease.issued_at_ms + 30_000,
        };
        ledger
            .register(&transcript, lease.expires_at_ms, now_ms())
            .await?;
        ledger.issue(&transcript, [68; 32], now_ms()).await?;
        let pending = ledger.consume(&transcript, [68; 32], now_ms()).await?;
        tokio::time::sleep(Duration::from_millis(2)).await;
        let initial_claims = ResultClaims {
            id: transcript.challenge_id,
            revocation_generation: lease.generation,
            issued_at_ms: now_ms(),
            not_after_ms: lease.issued_at_ms + 30_000,
            evidence_digest: [69; 32],
            assessment_digest: [70; 32],
        };
        ledger.recheck(&pending, &transcript, now_ms()).await?;
        ledger
            .commit_authority(
                pending,
                &transcript,
                now_ms(),
                SignedAdmission {
                    claims: &initial_claims,
                    baseline: None,
                    receipt: b"{}",
                },
                lease,
            )
            .await?;
        let (renewed, state) =
            accelerator::status(&store, owner.pool_id, owner.slot, now_ms())?.unwrap();
        assert_eq!(state, State::Active);
        assert_eq!(renewed.generation, lease.generation);
        assert_eq!(renewed.expires_at_ms, initial_claims.not_after_ms);
        assert!(renewed.expires_at_ms < lease.expires_at_ms);
        assert_eq!(
            ledger.current(&transcript, now_ms()).await?.id,
            initial_claims.id
        );
        assert_eq!(
            accelerator::current_generation(&store, lease, now_ms())?,
            renewed
        );
        let lease = renewed;
        let transcript = Transcript {
            challenge_id: [71; 16],
            nonce: [72; 32],
            ..transcript
        };
        ledger.issue(&transcript, [68; 32], now_ms()).await?;
        let pending = ledger.consume(&transcript, [68; 32], now_ms()).await?;
        let pending_claims = ResultClaims {
            id: transcript.challenge_id,
            issued_at_ms: now_ms(),
            not_after_ms: initial_claims.not_after_ms + 10_000,
            evidence_digest: [73; 32],
            ..initial_claims
        };
        store.install_test_authority(&deployment, &signed_release)?;
        store.revoke_test_authority(deployment.service)?;
        let profiles = AppProfiles::new(
            ProviderEndpoints {
                provider_id: "test.example".into(),
                issuer_url: "https://test.example/issuer".into(),
                signaling: vec![],
                ice: vec![],
                apps_base: "https://test.example/actr/apps/".into(),
            },
            signer,
            600,
            dir.path().to_path_buf(),
        );
        let signature = operator
            .sign(&checked(deployment.signing_input())?)
            .to_bytes();
        let settings = Settings {
            asp_audience: "asp.example".into(),
            deployment: deployment.clone(),
            authorization: DeploymentAuthorization::Operator {
                operator: Box::new(operator.verifying_key()),
                deployment_signature: signature,
                release: Box::new(signed_release),
            },
            profile,
            policy,
            profiles,
            allow_development_credentials: false,
            provider: Arc::new(NeverAppraise),
            asp: store.clone(),
            identities: SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await?,
        };
        let scope = Scope {
            realm: deployment.realm.clone(),
            audience: "test.example".into(),
            identity: deployment.service.to_string(),
            role: "launcher".into(),
        };
        let app = router(settings).await?;
        let launcher = SigningKey::from_bytes(&[18; 32]);
        let body = |lease| {
            json!({"owner":owner,"lease":lease,"challenge":([1u8;32]),
            "device_digest":deployment.device,"deployment_digest":deployment_digest})
        };
        let mut nonce = 1u8;
        for op in [
            "acquire",
            "status",
            "registration",
            "challenge",
            "evidence",
            "current",
            "receipt",
            "ready",
        ] {
            let payload = if op == "acquire" {
                body(None)
            } else {
                body(Some(lease))
            };
            assert_eq!(
                call_control(&app, &scope, &launcher, op, payload, nonce).await?,
                StatusCode::FORBIDDEN,
                "{op}"
            );
            nonce += 1;
        }
        assert_eq!(
            accelerator::status(&store, owner.pool_id, 0, now_ms())?
                .unwrap()
                .1,
            State::Active
        );
        let mut wrong_generation = lease;
        wrong_generation.generation += 1;
        assert_eq!(
            call_control(
                &app,
                &scope,
                &launcher,
                "revoke",
                body(Some(wrong_generation)),
                nonce,
            )
            .await?,
            StatusCode::FORBIDDEN
        );
        nonce += 1;
        ledger.invalidate(&transcript, now_ms()).await?;
        assert_eq!(
            accelerator::status(&store, owner.pool_id, 0, now_ms())?,
            Some((lease, State::Fenced))
        );
        assert!(ledger.current(&transcript, now_ms()).await.is_err());
        assert_eq!(
            call_control(&app, &scope, &launcher, "revoke", body(Some(lease)), nonce).await?,
            StatusCode::OK
        );
        assert!(
            ledger
                .commit_authority(
                    pending,
                    &transcript,
                    now_ms(),
                    SignedAdmission {
                        claims: &pending_claims,
                        baseline: None,
                        receipt: b"{}",
                    },
                    lease,
                )
                .await
                .is_err()
        );
        assert!(ledger.current(&transcript, now_ms()).await.is_err());
        nonce += 1;
        let mut cleanup = body(Some(lease));
        cleanup["challenge"] = json!(([4u8; 32]));
        cleanup["cleanup"] = json!({"cgroup_drained":true,"nodes_removed":true,"engine_idle":true});
        let mut incomplete = cleanup.clone();
        incomplete["cleanup"]["engine_idle"] = json!(false);
        assert_eq!(
            call_control(&app, &scope, &launcher, "release", incomplete, nonce).await?,
            StatusCode::FORBIDDEN
        );
        nonce += 1;
        assert_eq!(
            call_control(&app, &scope, &launcher, "release", cleanup, nonce).await?,
            StatusCode::OK
        );
        assert_eq!(
            accelerator::status(&store, owner.pool_id, 0, now_ms())?
                .unwrap()
                .1,
            State::Released
        );
        nonce += 1;
        assert_eq!(
            call_control(&app, &scope, &launcher, "acquire", body(None), nonce).await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            accelerator::status(&store, owner.pool_id, 0, now_ms())?
                .unwrap()
                .1,
            State::Released
        );
        task.abort();
        Ok(())
    }

    #[derive(Default)]
    struct Unavailable(AtomicUsize);

    #[async_trait::async_trait]
    impl ReleaseBaselineAuthority for Unavailable {
        async fn current(
            &self,
            _: [u8; 32],
        ) -> Result<Option<super::super::release_baseline::ApprovedReleaseBaseline>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }

    #[tokio::test]
    async fn baseline_gate_retains_cleanup_when_unavailable_and_retries_current_state() {
        let authority = Arc::new(Unavailable::default());
        let gate = BaselineGate {
            authority: authority.clone(),
            scope: ReleaseBaselineScope {
                trust: super::super::release_baseline::TrustBinding::FreshAsp {
                    profile_sha256: [1; 32],
                },
                inventory: [2; 32],
                reference: [3; 32],
                launch: [4; 32],
                boot: [5; 32],
            },
            guard: Mutex::new(None),
        };
        assert!(gate.guard().await.is_err());
        assert!(gate.guard().await.is_err());
        assert_eq!(authority.0.load(Ordering::SeqCst), 2);
        assert!(gate.guard.lock().await.is_none());
        assert!(!requires_current_authority("revoke"));
        assert!(!requires_current_authority("release"));
    }

    #[test]
    fn transient_signer_error_classification() {
        let direct = anyhow::Error::new(SignerUnavailable);
        let wrapped = anyhow::Error::new(SignerUnavailable).context("status signing");
        assert!(is_transient_error(&direct));
        assert!(is_transient_error(&wrapped));
        for msg in [
            "Realm key changed",
            "Signer reply invalid",
            "authorization unavailable or revoked",
        ] {
            assert!(!is_transient_error(&anyhow::anyhow!("{msg}")));
        }
    }

    #[tokio::test]
    async fn signer_unavailable_returns_service_unavailable_instead_of_forbidden() -> Result<()> {
        use actr_protocol::verifier::compute::evidence::EvidenceProfile;
        use ed25519_dalek::{Signer as _, SigningKey};
        use issuer::{app_profile::ProviderEndpoints, signer_client_wrapper::SignerClientWrapper};
        use loran_asp::store::accelerator;
        use nonce_auth::storage::MemoryStorage;
        use signer::{
            GrpcClientConfig, KeyEncryptor, KeyStorage, SignerServiceConfig, create_grpc_service,
        };
        use sqlx::{Connection, SqliteConnection, sqlite::SqlitePoolOptions};

        let dir = tempfile::tempdir()?;
        let signer_config = SignerServiceConfig::default();
        let signer_storage = KeyStorage::from_config(
            &signer_config.storage,
            KeyEncryptor::no_encryption(),
            dir.path(),
        )
        .await?;
        let shared_key = "test-compute-authority-shared-key";
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        drop(listener);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let signer_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("signer runtime");
            rt.block_on(async move {
                let _ = tonic::transport::Server::builder()
                    .add_service(create_grpc_service(
                        signer_storage,
                        MemoryStorage::new(),
                        shared_key.into(),
                    ))
                    .serve_with_shutdown(address, async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });
        let signer = SignerClientWrapper::new(GrpcClientConfig {
            endpoint: format!("http://{address}"),
            loran_shared_key: shared_key.into(),
            timeout_seconds: 2,
            enable_tls: false,
            tls_domain: None,
            ca_cert: None,
            client_cert: None,
            client_key: None,
        });
        let (mut deployment, initial_release) = authority_inputs();
        let signer_name = format!("realm-verifier:{}", deployment.realm);
        let mut verifier = None;
        for _ in 0..50 {
            if let Ok((_, key)) = signer.ensure_named_key(&signer_name).await {
                verifier = Some(key);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        deployment.verifier = verifier.context("test Signer did not start")?;
        let evidence_profile = EvidenceProfile {
            infrastructure: "example/cpu-accelerator".into(),
            cpu_provider: "example/tee".into(),
            cpu_format: "dcap/tdx-quote/1".into(),
            boot_format: "edk2/ccel-sha384/1".into(),
            accelerator_provider: "example/accelerator".into(),
            accelerator_format: "example/report/1".into(),
            accelerator_count: 1,
            reference_digest: hex::encode(deployment.reference),
        };
        deployment.hardware_profile = checked(evidence_profile.digest())?;
        let mut release = initial_release.release;
        release.hardware_profile_sha256 = hex::encode(deployment.hardware_profile);
        let operator = SigningKey::from_bytes(&[19; 32]);
        let signed_release = release.sign(&operator)?;
        deployment.release = signed_release.release.digest()?;
        let profile = json!({"app":{"name":deployment.realm}})
            .to_string()
            .into_bytes();
        deployment.profile = hash_bytes(&profile);
        let deployment_digest = checked(deployment.digest())?;
        let policy = Policy {
            pool_id: deployment.pool,
            realm: deployment.realm.clone(),
            service_id: deployment.service,
            profile_sequence: deployment.profile_sequence,
            deployment_digest,
            release_digest: deployment.release,
            profile: evidence_profile,
            measurements: super::super::provider::Measurements {
                launch: [31; 32],
                device: deployment.device,
                model: "fixture".into(),
                driver: "fixture".into(),
                firmware: "fixture".into(),
            },
            boot_digest: [32; 32],
            allow_unknown_accelerator_expiry: false,
        };
        let owner = Owner {
            pool_id: deployment.pool,
            service_id: deployment.service,
            operation_id: Uuid::new_v4(),
            instance_id: Uuid::new_v4(),
            revision: 1,
            slot: 0,
            release_digest: deployment.archive,
        };
        let asp_path = dir.path().join("asp.db");
        let store = Arc::new(Store::open(&asp_path)?);
        let mut db = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(&asp_path),
        )
        .await?;
        let package = serde_json::to_value(&signed_release.release.package)?;
        let capacity = json!({"backend":"vm","profiles":["actr.container/1"],"architecture":"x86_64",
            "cpu_millis":1000,"memory_bytes":1024,"storage_bytes":1024});
        let profile_document = String::from_utf8(profile.clone())?;
        let service = json!({
            "id":owner.service_id,"pool_id":owner.pool_id,"name":"demo","package":package,
            "state":"pending","revision":owner.revision,"realm":deployment.realm,
            "application":{"signed_profile":profile_document},
            "deployment":{"package":package,"realm":deployment.realm,"realm_profile":profile_document,
                "issuer":"","signaling":"","ice_urls":[],"service_href":"","open_join":false,"generate_peer_acl":true,
                "profile_sequence":deployment.profile_sequence,"cpu_millis":1000,"memory_bytes":1024,"storage_bytes":1024}
        });
        let operation = json!({"id":owner.operation_id,"service_id":owner.service_id,"revision":owner.revision,
            "action":"start","phase":"running","detail":"","needs_realm":false,"claimed":true});
        sqlx::query("INSERT INTO pools VALUES (?,'test','certificate',1,?,?)")
            .bind(owner.pool_id.to_string())
            .bind(capacity.to_string())
            .bind(i64::try_from(now_ms() / 1000)?)
            .execute(&mut db)
            .await?;
        sqlx::query("INSERT INTO services VALUES (?,?)")
            .bind(owner.service_id.to_string())
            .bind(service.to_string())
            .execute(&mut db)
            .await?;
        sqlx::query("INSERT INTO operations VALUES (?,?,?,NULL)")
            .bind(owner.operation_id.to_string())
            .bind(owner.service_id.to_string())
            .bind(operation.to_string())
            .execute(&mut db)
            .await?;
        let lease = accelerator::acquire(&store, owner, now_ms(), 60_000)?;
        let profiles = AppProfiles::new(
            ProviderEndpoints {
                provider_id: "test.example".into(),
                issuer_url: "https://test.example/issuer".into(),
                signaling: vec![],
                ice: vec![],
                apps_base: "https://test.example/actr/apps/".into(),
            },
            signer,
            600,
            dir.path().to_path_buf(),
        );
        let signature = operator
            .sign(&checked(deployment.signing_input())?)
            .to_bytes();
        let settings = Settings {
            asp_audience: "asp.example".into(),
            deployment: deployment.clone(),
            authorization: DeploymentAuthorization::Operator {
                operator: Box::new(operator.verifying_key()),
                deployment_signature: signature,
                release: Box::new(signed_release),
            },
            profile,
            policy,
            profiles,
            allow_development_credentials: false,
            provider: Arc::new(NeverAppraise),
            asp: store,
            identities: SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await?,
        };
        let scope = Scope {
            realm: deployment.realm.clone(),
            audience: "test.example".into(),
            identity: deployment.service.to_string(),
            role: "launcher".into(),
        };
        let app = router(settings).await?;
        let launcher = SigningKey::from_bytes(&[18; 32]);
        let body = |lease| {
            json!({"owner":owner,"lease":lease,"challenge":([1u8;32]),
            "device_digest":deployment.device,"deployment_digest":deployment_digest})
        };
        assert_eq!(
            call_control(&app, &scope, &launcher, "revoke", body(Some(lease)), 1).await?,
            StatusCode::OK
        );
        let _ = shutdown_tx.send(());
        tokio::task::spawn_blocking(move || signer_thread.join())
            .await?
            .expect("signer thread");
        assert!(
            tokio::net::TcpStream::connect(address).await.is_err(),
            "test Signer listener must be closed before testing outage"
        );
        let mut cleanup = body(Some(lease));
        cleanup["challenge"] = json!(([4u8; 32]));
        cleanup["cleanup"] = json!({"cgroup_drained":true,"nodes_removed":true,"engine_idle":true});
        let mut incomplete = cleanup.clone();
        incomplete["cleanup"]["engine_idle"] = json!(false);
        assert_eq!(
            call_control(&app, &scope, &launcher, "release", incomplete, 2).await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call_control(&app, &scope, &launcher, "release", cleanup, 3).await?,
            StatusCode::SERVICE_UNAVAILABLE
        );
        Ok(())
    }
}
