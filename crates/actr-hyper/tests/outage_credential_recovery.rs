//! End-to-end regression tests for issue #987:
//! Recover when the access credential expires during a signaling outage.
//!
//! Covers:
//! 1. Short-lived access credential with valid renewal authority; signaling and
//!    issuer disconnected shortly before expiry and held unavailable across
//!    expiry.
//! 2. Server restoration -> bounded soft renewal, authenticated signaling
//!    reconnect, relay identity enrollment, and a successful dependent RPC over
//!    the relay transport without restarting the process.
//! 3. Restoration before expiry as a control, plus revoked membership (403)
//!    remaining terminally blocked without a retry storm.
//! 4. Sustained loss of reachability surfaced via `ReachabilityHealth` with
//!    credential-free diagnostics.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use actr_config::IceTransportPolicy;
use actr_framework::{Bytes, Context, MessageDispatcher, Workload};
use actr_hyper::lifecycle::SessionPhase;
use actr_hyper::{
    ActrRef, Hyper, HyperConfig, Node, ReachabilityHealth, ReachabilityUnhealthyReason, StaticTrust,
};
use actr_mock_loran::MockLoranServer;
use actr_protocol::prost::Message as ProstMessage;
use actr_protocol::{ActrId, ActrType, RpcEnvelope, RpcRequest};
use async_trait::async_trait;
use tempfile::TempDir;

#[derive(Clone, PartialEq, ProstMessage)]
pub struct EchoRequest {
    #[prost(bytes = "vec", tag = "1")]
    pub payload: Vec<u8>,
}

#[derive(Clone, PartialEq, ProstMessage)]
pub struct EchoResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub payload: Vec<u8>,
}

impl RpcRequest for EchoRequest {
    type Response = EchoResponse;

    fn route_key() -> &'static str {
        "echo"
    }
}

struct EchoWorkload;

#[async_trait]
impl Workload for EchoWorkload {
    type Dispatcher = EchoDispatcher;
}

struct EchoDispatcher;

#[async_trait]
impl MessageDispatcher for EchoDispatcher {
    type Workload = EchoWorkload;

    async fn dispatch<C: Context>(
        _workload: &Self::Workload,
        envelope: RpcEnvelope,
        _ctx: &C,
    ) -> actr_protocol::ActrResult<Bytes> {
        match envelope.route_key.as_str() {
            "echo" => Ok(envelope.payload.unwrap_or_default()),
            other => Err(actr_protocol::ActrError::InvalidArgument(format!(
                "unknown route: {other}"
            ))),
        }
    }
}

fn relay_only_runtime_config(
    dir: &TempDir,
    server: &MockLoranServer,
    name: &str,
) -> actr_config::RuntimeConfig {
    // Force peer traffic through the authenticated WSS Relay path (no TURN
    // servers configured) so a successful dependent RPC directly proves relay
    // identity enrollment as well as signaling discovery/reconnect.
    let webrtc = actr_config::WebRtcConfig {
        ice_transport_policy: IceTransportPolicy::Relay,
        ice_servers: Vec::new(),
        ..Default::default()
    };

    actr_config::RuntimeConfig {
        package: actr_config::PackageInfo {
            name: name.to_string(),
            actr_type: ActrType {
                publisher: "test-publisher".to_string(),
                name: name.to_string(),
                version: "1.0.0".to_string(),
            },
            description: None,
            authors: vec![],
            license: None,
        },
        signaling_url: url::Url::parse(&server.ws_url()).unwrap(),
        realm: "test987@example.com".to_string(),
        issuer_endpoint: format!("{}/issuer", server.http_url()),
        verifier: None,
        realm_client_key: None,
        visible_in_discovery: true,
        acl: None,
        mailbox_path: None,
        scripts: HashMap::new(),
        webrtc,
        observability: actr_config::ObservabilityConfig {
            filter_level: "warn".to_string(),
            tracing_enabled: false,
            tracing_endpoint: String::new(),
            tracing_service_name: format!("issue-987-{name}"),
            logs_enabled: false,
            ca_cert_path: None,
        },
        config_dir: dir.path().to_path_buf(),
        trust: vec![],
        package_path: None,
        web: None,
        storage_root: None,
        workload_config: Default::default(),
        wasi_data_dir: None,
        wasi_data_access: actr_config::WasiDataAccess::default(),
        oci: None,
        actrium: None,
    }
}

async fn start_linked_node(
    dir: &TempDir,
    server: &MockLoranServer,
    name: &str,
    disconnect_grace: Duration,
) -> ActrRef {
    let hyper = Hyper::new(HyperConfig::new(
        dir.path(),
        Arc::new(StaticTrust::dev_only()),
    ))
    .await
    .unwrap()
    .with_reachability_disconnect_grace(disconnect_grace);

    let config = relay_only_runtime_config(dir, server, name);
    let issuer = config.issuer_endpoint.clone();
    Node::from_hyper(hyper, config)
        .link(EchoWorkload)
        .await
        .expect("link workload")
        .register(&issuer)
        .await
        .expect("register node")
        .start()
        .await
        .expect("start node")
}

async fn call_echo_eventually(caller: &ActrRef, target: &ActrId, payload: &[u8], budget: Duration) {
    let service_type = ActrType {
        publisher: "test-publisher".to_string(),
        name: "ManagedService".to_string(),
        version: "1.0.0".to_string(),
    };
    let deadline = tokio::time::Instant::now() + budget;
    let mut last_err = String::new();
    loop {
        if let Ok(candidates) = caller.discover_route_candidates(&service_type, 1).await
            && candidates.contains(target)
        {
            match caller
                .call_remote::<EchoRequest>(
                    target.clone(),
                    EchoRequest {
                        payload: payload.to_vec(),
                    },
                    4_000,
                )
                .await
            {
                Ok(resp) => {
                    assert_eq!(resp.payload, payload);
                    return;
                }
                Err(err) => last_err = err.to_string(),
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "dependent RPC to {target} did not succeed within {budget:?}; last error: {last_err}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovers_when_access_credential_expires_during_signaling_and_issuer_outage() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init()
        .ok();
    let mut server = MockLoranServer::start_with_relay().await.unwrap();
    server.set_enforce_credential_expiry(true);
    server.set_heartbeat_interval_secs(2);

    // Caller gets a long-lived access credential (mimicking the unaffected
    // peer in the incident timeline).
    server.set_access_credential_ttl_secs(3600);
    let caller_dir = TempDir::new().unwrap();
    let caller = start_linked_node(
        &caller_dir,
        &server,
        "CallerService",
        Duration::from_secs(30),
    )
    .await;

    // Affected managed service gets a short-lived 4s access credential with a
    // valid long-lived renewal token.
    server.set_access_credential_ttl_secs(4);
    let service_dir = TempDir::new().unwrap();
    let service = start_linked_node(
        &service_dir,
        &server,
        "ManagedService",
        Duration::from_secs(30),
    )
    .await;
    let initial_service_id = service.actr_id();
    assert_eq!(service.reachability_health(), ReachabilityHealth::Healthy);

    // Baseline: dependent RPC over authenticated relay succeeds before the outage.
    call_echo_eventually(
        &caller,
        &initial_service_id,
        b"before-outage",
        Duration::from_secs(15),
    )
    .await;
    assert!(
        server.relay_frame_count() > 0,
        "baseline RPC must traverse the authenticated relay transport"
    );

    // Disconnect signaling + relay shortly before expiry and return HTTP 502
    // from signaling and issuer across access-credential expiry.
    server.set_signaling_unavailable(true);
    server.set_issuer_unavailable(true);
    server.pause_relay_enrollment();
    server.disconnect_all_signaling_clients().await;
    server.disconnect_relay_connections();

    // Hold the outage across the 4s access-credential expiry.
    let mut health_rx = service.subscribe_reachability_health();
    let unhealthy = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let current = *health_rx.borrow_and_update();
            if let ReachabilityHealth::Unhealthy(reason) = current {
                return reason;
            }
            health_rx.changed().await.unwrap();
        }
    })
    .await
    .expect(
        "sustained reachability loss across credential expiry must surface in health reporting",
    );

    assert!(
        matches!(
            unhealthy,
            ReachabilityUnhealthyReason::CredentialExpiredWhileDisconnected
                | ReachabilityUnhealthyReason::SignalingAuthRejected
        ),
        "unexpected unhealthy reason during outage across expiry: {unhealthy:?}"
    );
    // Diagnostics must never carry credential bytes, renewal tokens, or bodies.
    let snapshot = service.session_state().unwrap().snapshot().await;
    let rendered = format!("{unhealthy} {unhealthy:?}");
    assert!(!rendered.contains(&base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        &snapshot.credential.claims,
    )));
    assert!(!rendered.contains(&base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        &snapshot.renewal_token,
    )));

    // Restore future minted credentials to a normal lifetime, then restore
    // signaling, issuer, and relay enrollment.
    let renews_before_restore = server.renew_request_count();
    server.set_access_credential_ttl_secs(600);
    server.set_issuer_unavailable(false);
    server.resume_relay_enrollment();
    server.set_signaling_unavailable(false);

    // Verify bounded renewal, reachability health recovery, stable ActrId, and
    // a successful dependent RPC without restarting the service process.
    tokio::time::timeout(Duration::from_secs(20), async {
        health_rx
            .wait_for(|health| *health == ReachabilityHealth::Healthy)
            .await
            .unwrap();
    })
    .await
    .expect("service reachability health must recover after signaling and issuer return");

    call_echo_eventually(
        &caller,
        &initial_service_id,
        b"after-outage",
        Duration::from_secs(20),
    )
    .await;

    assert_eq!(
        service.actr_id(),
        initial_service_id,
        "managed service identity must remain stable across soft renewal / reissue"
    );
    let renew_delta = server
        .renew_request_count()
        .saturating_sub(renews_before_restore);
    assert!(
        (1..=4).contains(&renew_delta),
        "renewal after outage restoration must be bounded (got {renew_delta} renew calls)"
    );

    caller.shutdown();
    service.shutdown();
    caller.wait_for_shutdown().await;
    service.wait_for_shutdown().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restoration_before_expiry_reconnects_as_control() {
    let mut server = MockLoranServer::start_with_relay().await.unwrap();
    server.set_enforce_credential_expiry(true);
    server.set_heartbeat_interval_secs(2);
    server.set_access_credential_ttl_secs(60);

    let caller_dir = TempDir::new().unwrap();
    let caller = start_linked_node(
        &caller_dir,
        &server,
        "CallerControl",
        Duration::from_secs(30),
    )
    .await;
    let service_dir = TempDir::new().unwrap();
    let service = start_linked_node(
        &service_dir,
        &server,
        "ManagedService",
        Duration::from_secs(30),
    )
    .await;
    let service_id = service.actr_id();

    call_echo_eventually(
        &caller,
        &service_id,
        b"control-before",
        Duration::from_secs(15),
    )
    .await;

    // Brief signaling outage restored well before credential expiry and grace.
    server.set_signaling_unavailable(true);
    server.disconnect_all_signaling_clients().await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        service.reachability_health(),
        ReachabilityHealth::Healthy,
        "brief outage before expiry and within grace must remain Healthy"
    );

    server.set_signaling_unavailable(false);
    call_echo_eventually(
        &caller,
        &service_id,
        b"control-after",
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(service.renew_count_hint(&server), 0);

    caller.shutdown();
    service.shutdown();
    caller.wait_for_shutdown().await;
    service.wait_for_shutdown().await;
    server.shutdown().await;
}

trait RenewHint {
    fn renew_count_hint(&self, server: &MockLoranServer) -> u32;
}
impl RenewHint for ActrRef {
    fn renew_count_hint(&self, server: &MockLoranServer) -> u32 {
        server.renew_request_count() + server.reissue_request_count()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_membership_remains_terminally_blocked_and_unhealthy() {
    let mut server = MockLoranServer::start_with_relay().await.unwrap();
    server.set_enforce_credential_expiry(true);
    server.set_heartbeat_interval_secs(1);
    server.set_access_credential_ttl_secs(3);

    let service_dir = TempDir::new().unwrap();
    let service = start_linked_node(
        &service_dir,
        &server,
        "RevokedService",
        Duration::from_secs(30),
    )
    .await;
    let service_id = service.actr_id();

    // Revoke membership and disconnect across credential expiry.
    server.revoke_actr(&service_id).await;
    server.disconnect_all_signaling_clients().await;
    server.disconnect_relay_connections();

    let mut health_rx = service.subscribe_reachability_health();
    tokio::time::timeout(Duration::from_secs(10), async {
        health_rx
            .wait_for(|health| {
                *health
                    == ReachabilityHealth::Unhealthy(ReachabilityUnhealthyReason::MembershipDenied)
            })
            .await
            .unwrap();
    })
    .await
    .expect("revoked membership must drive reachability health to MembershipDenied");

    assert_eq!(
        service.session_state().unwrap().phase().await,
        SessionPhase::RealmUnavailable
    );

    // Wait several heartbeat/relay intervals and verify no further Issuer/Relay
    // retry storm happens once terminal denial is recorded.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let renews_settled = server.renew_request_count();
    let reissues_settled = server.reissue_request_count();
    let relay_401_settled = server.relay_identity_401_count();
    tokio::time::sleep(Duration::from_secs(3)).await;

    assert_eq!(
        server.renew_request_count(),
        renews_settled,
        "terminal membership denial must stop further /renew attempts"
    );
    assert_eq!(
        server.reissue_request_count(),
        reissues_settled,
        "terminal membership denial must stop further /reissue attempts"
    );
    assert_eq!(
        server.relay_identity_401_count(),
        relay_401_settled,
        "terminal membership denial must stop further /relay-identity probes"
    );

    service.shutdown();
    service.wait_for_shutdown().await;
    server.shutdown().await;
}
