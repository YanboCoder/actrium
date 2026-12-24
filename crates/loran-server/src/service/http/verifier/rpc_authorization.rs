//! Short-lived authorization for an already authenticated physical RPC channel.
use super::*;
use actr_protocol::{
    app_profile::{AppPackageSelection, AppProfilePackage},
    verifier::rpc::{Channel, Claims, Grant, MAX_TTL_MS, Request, signing_input},
};
use platform::realm::acl::ActrAcl;

struct Prepared {
    context: Context,
    caller_id: ActrId,
    service_id: ActrId,
    caller: Identity,
    service: Identity,
    measured: bool,
}

#[derive(Clone)]
struct RuntimeBinding {
    admission: [u8; 16],
    instance: uuid::Uuid,
    actor_key_digest: [u8; 32],
    runtime_context: [u8; 32],
    lease_generation: u64,
    launch_digest: [u8; 32],
    deployment_digest: [u8; 32],
    guest_digest: [u8; 32],
    authority_digest: [u8; 32],
    not_after_ms: u64,
    controlled: bool,
}

impl RuntimeBinding {
    fn from_current(current: runtime_assurance::Current) -> Result<Self> {
        let runtime_context = hash_json(
            "actrium/rpc-runtime-context/1",
            serde_json::json!(current.execution.fields().map_err(|_| Error::Invalid)?),
        );
        Ok(Self {
            admission: current.admission,
            instance: current.execution.instance_id,
            actor_key_digest: current.execution.actr_key_digest,
            runtime_context,
            lease_generation: current.execution.lease_generation,
            launch_digest: current.execution.launch_digest,
            deployment_digest: current.execution.deployment_digest,
            guest_digest: current.guest_key_digest.ok_or(Error::Invalid)?,
            authority_digest: current.authority_digest.ok_or(Error::Invalid)?,
            not_after_ms: current.not_after_ms,
            controlled: current.controlled,
        })
    }

    fn authorize(&self, channel: &Channel, now: u64) -> Result<()> {
        if !self.controlled
            || now >= self.not_after_ms
            || self.instance.to_string() != channel.service_runtime
            || hash_bytes(&channel.service_key) != self.actor_key_digest
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    fn remains_current(&self, latest: &Self, deadline: u64) -> bool {
        self.admission == latest.admission
            && self.instance == latest.instance
            && self.actor_key_digest == latest.actor_key_digest
            && self.runtime_context == latest.runtime_context
            && self.lease_generation == latest.lease_generation
            && self.launch_digest == latest.launch_digest
            && self.deployment_digest == latest.deployment_digest
            && self.guest_digest == latest.guest_digest
            && self.authority_digest == latest.authority_digest
            && latest.controlled
            && latest.not_after_ms >= deadline
    }
}

// A Profile permits one directed edge, not every package visible to a Front.
fn selected_target<'a>(
    selection: &'a AppPackageSelection,
    caller: &ActrType,
    service: &ActrType,
) -> Result<&'a AppProfilePackage> {
    selection.check().map_err(|_| Error::Trust)?;
    let caller = caller.to_program_identity();
    let service = service.to_program_identity();
    if caller == service {
        return Err(Error::Forbidden);
    }
    let mut sources = selection.packages.values().filter(|p| p.r#type == caller);
    let source = sources.next().ok_or(Error::Forbidden)?;
    if sources.next().is_some() {
        return Err(Error::Forbidden);
    }
    let mut targets = selection
        .packages
        .iter()
        .filter(|(_, package)| package.r#type == service);
    let (reference, target) = targets.next().ok_or(Error::Forbidden)?;
    if targets.next().is_some() || !source.dependencies.values().any(|value| value == reference) {
        return Err(Error::Forbidden);
    }
    Ok(target)
}

fn profile_requires_measured(target: &AppProfilePackage) -> Result<bool> {
    match target.extensions.get("measured_rpc") {
        None | Some(serde_json::Value::Bool(false)) => Ok(false),
        Some(serde_json::Value::Bool(true)) => Ok(true),
        Some(_) => Err(Error::Trust),
    }
}

fn authorization_mode(
    required: bool,
    configured_realm: bool,
    configured_target: bool,
) -> Result<bool> {
    if configured_target {
        if !required {
            return Err(Error::Policy);
        }
        Ok(true)
    } else if required {
        if configured_realm {
            Err(Error::Missing)
        } else {
            Err(Error::NotConfigured)
        }
    } else {
        Ok(false)
    }
}

fn same_identity(first: &Identity, latest: &Identity) -> bool {
    first.kind == latest.kind
        && first.member == latest.member
        && first.client == latest.client
        && first.public_key == latest.public_key
        && first.owner == latest.owner
}

async fn authorize_pair(
    conn: &mut SqliteConnection,
    selection: &AppPackageSelection,
    caller_id: &ActrId,
    service_id: &ActrId,
    caller: &Identity,
    service: &Identity,
) -> Result<bool> {
    let target = selected_target(selection, &caller.kind, &service.kind)?;
    let required = profile_requires_measured(target)?;
    if !ActrAcl::can_discover_actr_on(
        conn,
        &caller_id.realm,
        &caller.kind.to_program_identity(),
        service_id,
        &service.kind.to_program_identity(),
    )
    .await
    .map_err(unavailable)?
    {
        return Err(Error::Forbidden);
    }
    Ok(required)
}

async fn prepare(server: &Verifier, requester: &Caller, request: &Request) -> Result<Prepared> {
    let channel = request.channel.as_ref().ok_or(Error::Invalid)?;
    let caller_id = target_id(&requester.id.realm, &channel.caller)?;
    let service_id = target_id(&requester.id.realm, &channel.service)?;
    if caller_id == service_id
        || (requester.id != caller_id && requester.id != service_id)
        || request.requester != requester.id.to_string_repr()
    {
        return Err(Error::Forbidden);
    }

    // Take the accepted Profile, both live identities, and ACL from one
    // snapshot. No external operation holds this transaction open.
    let mut tx = server.pool.begin().await?;
    let context = server
        .context(&mut tx, requester, &request.policy_digest)
        .await?;
    if context.profile.sequence != request.profile_sequence {
        return Err(Error::Changed);
    }
    let caller = identity(&mut tx, &caller_id).await?.ok_or(Error::Missing)?;
    let service = identity(&mut tx, &service_id)
        .await?
        .ok_or(Error::Missing)?;
    if caller.public_key.as_deref() != Some(channel.caller_key.as_slice())
        || service.public_key.as_deref() != Some(channel.service_key.as_slice())
        || channel.caller_key == channel.service_key
    {
        return Err(Error::Changed);
    }
    let selection = context.profile.selection.as_ref().ok_or(Error::Forbidden)?;
    let required = authorize_pair(
        &mut tx,
        selection,
        &caller_id,
        &service_id,
        &caller,
        &service,
    )
    .await?;
    tx.commit().await?;

    let (configured_realm, configured_target) = match &server.runtime_assurance {
        Some(source) => (
            source.is_for_realm(&service_id.realm),
            source.targets(&service_id, &service).await?,
        ),
        None => (false, false),
    };
    let measured = authorization_mode(required, configured_realm, configured_target)?;
    Ok(Prepared {
        context,
        caller_id,
        service_id,
        caller,
        service,
        measured,
    })
}

async fn runtime(
    server: &Verifier,
    prepared: &Prepared,
    channel: &Channel,
) -> Result<Option<RuntimeBinding>> {
    if !prepared.measured {
        return Ok(None);
    }
    let source = server
        .runtime_assurance
        .as_ref()
        .ok_or(Error::NotConfigured)?;
    let current = source
        .read(
            server,
            &prepared.context,
            &prepared.service_id,
            &prepared.service,
            now_ms(),
        )
        .await?;
    let binding = RuntimeBinding::from_current(current)?;
    binding.authorize(channel, now_ms())?;
    Ok(Some(binding))
}

pub(super) async fn query(server: &Verifier, caller: Caller, request: Request) -> Result<Grant> {
    request.validate().map_err(|_| Error::Invalid)?;
    let channel = request.channel.as_ref().ok_or(Error::Invalid)?;
    // A fresh request nonce is consumed even if policy or later signing fails.
    let nonce = hash_json(
        "actrium/rpc-authorization-nonce/1",
        serde_json::json!([caller.id.to_string_repr(), hex::encode(&request.nonce)]),
    );
    server
        .nonces
        .set(
            &hex::encode(nonce),
            Some("verifier-rpc/1"),
            Duration::from_secs(120),
        )
        .await
        .map_err(|error| match error {
            NonceError::DuplicateNonce => Error::Unauthenticated,
            error => unavailable(error),
        })?;

    let initial = prepare(server, &caller, &request).await?;
    let binding = runtime(server, &initial, channel).await?;
    let now = now_ms();
    let mut deadline = now
        .saturating_add(MAX_TTL_MS)
        .min(caller.claims.expires_at.saturating_mul(1000));
    if let Some(binding) = &binding {
        deadline = deadline.min(binding.not_after_ms);
    }
    if now >= deadline {
        return Err(Error::Expired);
    }
    let mut claims = Claims {
        request_digest: request.digest().to_vec(),
        issued_at_ms: now,
        not_after_ms: deadline,
        measured: binding.is_some(),
        debug: false,
        instance: String::new(),
        lease_generation: 0,
        admission: Vec::new(),
        launch_digest: Vec::new(),
        deployment_digest: Vec::new(),
        guest_digest: Vec::new(),
        profile_digest: initial.context.profile_sha256.to_vec(),
        authority_digest: initial.context.profile_sha256.to_vec(),
    };
    if let Some(binding) = &binding {
        claims.debug = false;
        claims.instance = binding.instance.to_string();
        claims.lease_generation = binding.lease_generation;
        claims.admission = binding.admission.to_vec();
        claims.launch_digest = binding.launch_digest.to_vec();
        claims.deployment_digest = binding.deployment_digest.to_vec();
        claims.guest_digest = binding.guest_digest.to_vec();
        claims.authority_digest = binding.authority_digest.to_vec();
    }
    let signature = server
        .sign(
            &caller.id.realm,
            &initial.context.config,
            &signing_input(&claims).map_err(|_| Error::Invalid)?,
        )
        .await?;

    let latest = prepare(server, &caller, &request).await?;
    if latest.context.profile_sha256 != initial.context.profile_sha256
        || latest.context.config_digest != initial.context.config_digest
        || latest.caller_id != initial.caller_id
        || latest.service_id != initial.service_id
        || latest.measured != initial.measured
        || !same_identity(&initial.caller, &latest.caller)
        || !same_identity(&initial.service, &latest.service)
    {
        return Err(Error::Changed);
    }
    let current = runtime(server, &latest, channel).await?;
    match (&binding, &current) {
        (Some(before), Some(after)) if before.remains_current(after, claims.not_after_ms) => {}
        (None, None) => {}
        _ => return Err(Error::Changed),
    }
    if now_ms() >= claims.not_after_ms {
        return Err(Error::Expired);
    }
    Ok(Grant {
        claims: Some(claims),
        signature,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FRONT: &str = "example.org/front@1.0.0";
    const SERVICE: &str = "example.org/service@1.0.0";

    fn selection() -> AppPackageSelection {
        serde_json::from_value(json!({
            "primary_package":"service",
            "front_package":"front",
            "packages":{
                "front":{
                    "type":FRONT,
                    "href":"https://example.org/front.actr",
                    "sha256":hex::encode([1;32]),
                    "dependencies":{"service":"service"}
                },
                "service":{
                    "type":SERVICE,
                    "href":"https://example.org/service.actr",
                    "sha256":hex::encode([2;32])
                }
            }
        }))
        .unwrap()
    }

    fn kind(name: &str) -> ActrType {
        ActrType::from_program_identity(name).unwrap()
    }

    fn identity_for(name: &str, public_key: u8) -> Identity {
        Identity {
            kind: kind(name),
            member: "member".into(),
            client: "client".into(),
            public_key: Some(vec![public_key; 32]),
            owner: false,
        }
    }

    fn channel() -> Channel {
        Channel {
            caller: "1.demo@example.org".into(),
            service: "2.demo@example.org".into(),
            caller_runtime: "front-instance".into(),
            service_runtime: uuid::Uuid::from_u128(1).to_string(),
            transport: "relay".into(),
            channel_id: "channel-1".into(),
            caller_key: vec![1; 32],
            service_key: vec![2; 32],
            caller_noise: vec![3; 32],
            service_noise: vec![4; 32],
            handshake_hash: vec![5; 32],
            transcript_digest: vec![6; 32],
            transport_binding: vec![7; 32],
            generation: 1,
        }
    }

    fn binding() -> RuntimeBinding {
        RuntimeBinding {
            admission: [8; 16],
            instance: uuid::Uuid::from_u128(1),
            actor_key_digest: hash_bytes(&[2; 32]),
            runtime_context: [12; 32],
            lease_generation: 3,
            launch_digest: [9; 32],
            deployment_digest: [10; 32],
            guest_digest: [11; 32],
            authority_digest: [13; 32],
            not_after_ms: 200,
            controlled: true,
        }
    }

    #[test]
    fn signed_selection_requires_an_unambiguous_direct_dependency() {
        let mut profile = selection();
        assert!(selected_target(&profile, &kind(FRONT), &kind(SERVICE)).is_ok());
        assert!(selected_target(&profile, &kind(SERVICE), &kind(FRONT)).is_err());
        assert!(selected_target(&profile, &kind(FRONT), &kind(FRONT)).is_err());
        profile
            .packages
            .get_mut("front")
            .unwrap()
            .dependencies
            .clear();
        assert!(selected_target(&profile, &kind(FRONT), &kind(SERVICE)).is_err());
        let mut profile = selection();
        let duplicate = profile.packages["service"].clone();
        profile.packages.insert("duplicate".into(), duplicate);
        assert!(selected_target(&profile, &kind(FRONT), &kind(SERVICE)).is_err());
    }

    #[test]
    fn malformed_measured_policy_cannot_select_ordinary_authorization() {
        let mut target = selection().packages.remove("service").unwrap();
        assert!(!profile_requires_measured(&target).unwrap());
        target.extensions.insert("measured_rpc".into(), json!(true));
        assert!(profile_requires_measured(&target).unwrap());
        target
            .extensions
            .insert("measured_rpc".into(), json!(false));
        assert!(!profile_requires_measured(&target).unwrap());
        for invalid in [json!(null), json!("false"), json!(0), json!({})] {
            target.extensions.insert("measured_rpc".into(), invalid);
            assert!(profile_requires_measured(&target).is_err());
        }
        assert!(!authorization_mode(false, false, false).unwrap());
        assert!(authorization_mode(true, true, true).unwrap());
        assert!(authorization_mode(false, true, true).is_err());
        assert!(!authorization_mode(false, true, false).unwrap());
        assert!(authorization_mode(true, true, false).is_err());
        assert!(authorization_mode(true, false, false).is_err());
    }

    #[tokio::test]
    async fn current_acl_and_direct_profile_edge_are_both_required() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE actr_instance_acl(realm TEXT, serial_number INTEGER, acl BLOB);
             CREATE TABLE actr_acl(realm TEXT, source_realm TEXT, from_type TEXT,
                 to_type TEXT, access INTEGER, owner_key_id TEXT);
             CREATE TABLE managed_service_client(realm TEXT, client_key_id TEXT);
             CREATE TABLE managed_actr_registration(realm TEXT, client_key_id TEXT, managed_service INTEGER);
             INSERT INTO actr_acl VALUES('demo@example.org','demo@example.org',
                 'example.org/front@1.0.0','example.org/service@1.0.0',1,NULL);",
        )
        .execute(&pool)
        .await
        .unwrap();
        let caller_id = canonical_actr_id("1.demo@example.org").unwrap();
        let service_id = canonical_actr_id("2.demo@example.org").unwrap();
        let caller = identity_for(FRONT, 1);
        let service = identity_for(SERVICE, 2);
        let mut selection = selection();
        selection
            .packages
            .get_mut("service")
            .unwrap()
            .extensions
            .insert("measured_rpc".into(), json!(true));
        let mut connection = pool.acquire().await.unwrap();
        assert!(
            authorize_pair(
                &mut connection,
                &selection,
                &caller_id,
                &service_id,
                &caller,
                &service,
            )
            .await
            .unwrap()
        );
        sqlx::query("UPDATE actr_acl SET access=0")
            .execute(&mut *connection)
            .await
            .unwrap();
        assert!(matches!(
            authorize_pair(
                &mut connection,
                &selection,
                &caller_id,
                &service_id,
                &caller,
                &service,
            )
            .await,
            Err(Error::Forbidden)
        ));
        sqlx::query("UPDATE actr_acl SET access=1")
            .execute(&mut *connection)
            .await
            .unwrap();
        selection
            .packages
            .get_mut("front")
            .unwrap()
            .dependencies
            .clear();
        assert!(
            authorize_pair(
                &mut connection,
                &selection,
                &caller_id,
                &service_id,
                &caller,
                &service,
            )
            .await
            .is_err()
        );
        assert!(!same_identity(&caller, &identity_for(FRONT, 3)));
    }

    #[test]
    fn measured_grant_requires_the_current_instance_key_and_production_mode() {
        let current = binding();
        let mut actual = channel();
        assert!(current.authorize(&actual, 100).is_ok());
        actual.service_runtime = uuid::Uuid::from_u128(2).to_string();
        assert!(current.authorize(&actual, 100).is_err());
        actual = channel();
        actual.service_key[0] ^= 1;
        assert!(current.authorize(&actual, 100).is_err());
        assert!(current.authorize(&channel(), 200).is_err());
        let mut changed = current.clone();
        changed.controlled = false;
        assert!(changed.authorize(&channel(), 100).is_err());
    }

    #[test]
    fn replacement_revocation_and_shortened_deadline_invalidate_a_signed_result() {
        let current = binding();
        assert!(current.remains_current(&current, 150));
        for change in [
            |value: &mut RuntimeBinding| value.admission[0] ^= 1,
            |value: &mut RuntimeBinding| value.instance = uuid::Uuid::from_u128(2),
            |value: &mut RuntimeBinding| value.actor_key_digest[0] ^= 1,
            |value: &mut RuntimeBinding| value.runtime_context[0] ^= 1,
            |value: &mut RuntimeBinding| value.lease_generation += 1,
            |value: &mut RuntimeBinding| value.launch_digest[0] ^= 1,
            |value: &mut RuntimeBinding| value.deployment_digest[0] ^= 1,
            |value: &mut RuntimeBinding| value.guest_digest[0] ^= 1,
            |value: &mut RuntimeBinding| value.authority_digest[0] ^= 1,
            |value: &mut RuntimeBinding| value.controlled = false,
            |value: &mut RuntimeBinding| value.not_after_ms = 149,
        ] {
            let mut latest = current.clone();
            change(&mut latest);
            assert!(!current.remains_current(&latest, 150));
        }
        let mut renewed = current.clone();
        renewed.not_after_ms = 250;
        assert!(current.remains_current(&renewed, 150));
    }
}
