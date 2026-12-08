use super::*;
use crate::transport::secure_channel::SecureChannelState;
use actr_protocol::{ActrType, IdentityClaims};
use actr_runtime_mailbox::{MailboxStats, MessageRecord, StorageResult};
use async_trait::async_trait;
use ed25519_dalek::{Signer, SigningKey};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use uuid::Uuid;

// ─── helpers ─────────────────────────────────────────────────────────────

fn test_actr_id(serial: u64) -> ActrId {
    ActrId {
        realm: "test@example.com".to_string(),
        serial_number: serial,
    }
}

fn test_actr_type() -> ActrType {
    ActrType {
        publisher: "acme".to_string(),
        name: "node".to_string(),
        version: "1.0.0".to_string(),
    }
}

/// Generate reproducible Ed25519 key pair from a fixed seed
fn signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

/// Construct a complete AIdCredential that passes verification
fn make_valid_credential(
    sk: &SigningKey,
    actr_id: &ActrId,
    expires_at: u64,
    key_id: u32,
) -> AIdCredential {
    let claims = IdentityClaims {
        actr_id: actr_id.to_string_repr(),
        expires_at,
        realm: actr_id.realm.clone(),
        protocol_version: 1,
        issuer: actr_id.realm.clone(),
        provider: "provider.example".to_string(),
        audience: "actr.signaling".to_string(),
        actr_type: test_actr_type(),
        member: "member-1".to_string(),
        client_key: "0000000000000000".to_string(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: None,
        actr_public_key: None,
    };
    let claims_bytes = actr_protocol::prost::Message::encode_to_vec(&claims);
    let signature = sk.sign(&claims_bytes);
    AIdCredential {
        key_id,
        claims: claims_bytes.into(),
        signature: signature.to_bytes().to_vec().into(),
    }
}

fn future_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

fn past_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 1
}

// --- mock SignalingClient (same as issuer_key_cache tests, inlined to avoid module dependency) ---

struct NullSignaling;

#[async_trait]
impl crate::wire::SignalingClient for NullSignaling {
    async fn connect(&self) -> crate::transport::NetworkResult<()> {
        Ok(())
    }
    async fn disconnect(&self) -> crate::transport::NetworkResult<()> {
        Ok(())
    }
    fn is_connected(&self) -> bool {
        false
    }
    fn get_stats(&self) -> crate::wire::webrtc::SignalingStats {
        Default::default()
    }
    fn subscribe_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::wire::webrtc::SignalingEvent> {
        tokio::sync::broadcast::channel(1).1
    }
    async fn set_actr_id(&self, _: ActrId) {}
    async fn set_credential_state(&self, _: crate::lifecycle::CredentialState) {}
    async fn clear_identity(&self) {}
    async fn send_register_request(
        &self,
        _: actr_protocol::RegisterRequest,
    ) -> crate::transport::NetworkResult<actr_protocol::RegisterResponse> {
        unimplemented!()
    }
    async fn send_unregister_request(
        &self,
        _: ActrId,
        _: AIdCredential,
        _: Option<String>,
    ) -> crate::transport::NetworkResult<actr_protocol::UnregisterResponse> {
        unimplemented!()
    }
    async fn send_heartbeat(
        &self,
        _: ActrId,
        _: AIdCredential,
        _: actr_protocol::ServiceAvailabilityState,
        _: f32,
        _: f32,
    ) -> crate::transport::NetworkResult<actr_protocol::Pong> {
        unimplemented!()
    }
    async fn send_route_candidates_request(
        &self,
        _: ActrId,
        _: AIdCredential,
        _: actr_protocol::RouteCandidatesRequest,
    ) -> crate::transport::NetworkResult<actr_protocol::RouteCandidatesResponse> {
        unimplemented!()
    }
    async fn send_envelope(
        &self,
        _: actr_protocol::SignalingEnvelope,
    ) -> crate::transport::NetworkResult<()> {
        unimplemented!()
    }
    async fn receive_envelope(
        &self,
    ) -> crate::transport::NetworkResult<Option<actr_protocol::SignalingEnvelope>> {
        unimplemented!()
    }
    async fn get_signing_key(
        &self,
        _: ActrId,
        _: AIdCredential,
        _: u32,
    ) -> crate::transport::NetworkResult<(u32, Vec<u8>)> {
        Err(crate::transport::NetworkError::ConnectionError(
            "should not be called".into(),
        ))
    }
}

/// Construct WsAuthContext with pre-seeded public key (key_id already in cache, no signaling needed)
async fn make_auth_ctx(sk: &SigningKey, key_id: u32, local_actr: ActrId) -> WsAuthContext {
    let pubkey_bytes = sk.verifying_key().as_bytes().to_vec();
    let cache = IssuerKeyCache::new();
    cache.seed(key_id, &pubkey_bytes).await.unwrap();

    let local_credential = AIdCredential {
        key_id,
        claims: bytes::Bytes::new(),
        signature: bytes::Bytes::from(vec![0u8; 64]),
    };
    let cred_state = crate::lifecycle::CredentialState::new(local_credential, None, None);

    WsAuthContext {
        issuer_key_cache: cache,
        actr_id: local_actr,
        credential_state: cred_state,
        signaling_client: Arc::new(NullSignaling),
        peer_types: PeerTypes::default(),
    }
}

// ─── verify_credential ────────────────────────────────────────────────────

/// Happy path: valid credential + matching actr_id -> Some(())
#[tokio::test]
async fn verify_credential_valid_returns_some() {
    let sk = signing_key(1);
    let actr = test_actr_id(100);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let credential = make_valid_credential(&sk, &actr, future_ts(), 1);
    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actr);

    let result = WebSocketGate::verify_credential(&credential, &source_bytes, &ctx).await;
    assert_eq!(
        result,
        Some(test_actr_type()),
        "valid credential should pass and yield the verified Actr type"
    );
}

/// Signature flipped 1 bit -> verification fails -> None
#[tokio::test]
async fn verify_credential_tampered_signature_returns_none() {
    let sk = signing_key(2);
    let actr = test_actr_id(101);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let mut credential = make_valid_credential(&sk, &actr, future_ts(), 1);

    let mut sig = credential.signature.to_vec();
    sig[0] ^= 0xFF;
    credential.signature = sig.into();

    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actr);
    assert!(
        WebSocketGate::verify_credential(&credential, &source_bytes, &ctx)
            .await
            .is_none()
    );
}

/// Signature less than 64 bytes -> try_into fails -> None
#[tokio::test]
async fn verify_credential_short_signature_returns_none() {
    let sk = signing_key(3);
    let actr = test_actr_id(102);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let mut credential = make_valid_credential(&sk, &actr, future_ts(), 1);

    credential.signature = bytes::Bytes::from(vec![0u8; 32]); // too short

    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actr);
    assert!(
        WebSocketGate::verify_credential(&credential, &source_bytes, &ctx)
            .await
            .is_none()
    );
}

/// expires_at in the past -> expired -> None
#[tokio::test]
async fn verify_credential_expired_returns_none() {
    let sk = signing_key(4);
    let actr = test_actr_id(103);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let credential = make_valid_credential(&sk, &actr, past_ts(), 1);
    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actr);

    assert!(
        WebSocketGate::verify_credential(&credential, &source_bytes, &ctx)
            .await
            .is_none(),
        "expired credential should be rejected"
    );
}

/// claims.actr_id does not match ActrId from X-Actr-Source-ID -> None (prevent identity spoofing)
#[tokio::test]
async fn verify_credential_actr_id_mismatch_returns_none() {
    let sk = signing_key(5);
    let claimed_actr = test_actr_id(200); // Credential claims actr 200.
    let actual_source = test_actr_id(201); // Actual connecting peer is 201.
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;

    // The credential is signed for `claimed_actr(200)`, but the source ID is `actual_source(201)`.
    let credential = make_valid_credential(&sk, &claimed_actr, future_ts(), 1);
    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actual_source);

    assert!(
        WebSocketGate::verify_credential(&credential, &source_bytes, &ctx)
            .await
            .is_none(),
        "actr_id mismatch should be rejected"
    );
}

/// claims.realm or claims.issuer differing from the source Realm -> None
#[tokio::test]
async fn verify_credential_realm_or_issuer_mismatch_returns_none() {
    let sk = signing_key(5);
    let actr = test_actr_id(200);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actr);

    for (realm, issuer) in [
        ("other@example.com", actr.realm.as_str()),
        (actr.realm.as_str(), "other@example.com"),
    ] {
        let claims = IdentityClaims {
            actr_id: actr.to_string_repr(),
            expires_at: future_ts(),
            realm: realm.to_string(),
            protocol_version: 1,
            issuer: issuer.to_string(),
            provider: "provider.example".to_string(),
            audience: "actr.signaling".to_string(),
            actr_type: test_actr_type(),
            member: "member-1".to_string(),
            client_key: "0000000000000000".to_string(),
            role: actr_protocol::MemberRole::Owner as i32,
            development: None,
            actr_public_key: None,
        };
        let claims_bytes = actr_protocol::prost::Message::encode_to_vec(&claims);
        let credential = AIdCredential {
            key_id: 1,
            signature: sk.sign(&claims_bytes).to_bytes().to_vec().into(),
            claims: claims_bytes.into(),
        };
        assert!(
            WebSocketGate::verify_credential(&credential, &source_bytes, &ctx)
                .await
                .is_none(),
            "realm={realm} issuer={issuer} should be rejected"
        );
    }
}

/// Invalid protobuf bytes in `IdentityClaims` should fail decoding and return `None`.
#[tokio::test]
async fn verify_credential_invalid_claims_proto_returns_none() {
    let sk = signing_key(6);
    let actr = test_actr_id(104);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;

    // Build garbage claim bytes and sign them. The signature is valid, but the claims cannot be decoded.
    let garbage = b"\xFF\xFF\xFF\xFF\xFF";
    let signature = sk.sign(garbage);
    let credential = AIdCredential {
        key_id: 1,
        claims: bytes::Bytes::from(garbage.to_vec()),
        signature: signature.to_bytes().to_vec().into(),
    };
    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actr);

    assert!(
        WebSocketGate::verify_credential(&credential, &source_bytes, &ctx)
            .await
            .is_none()
    );
}

/// Invalid protobuf bytes in `source_id_bytes` should fail `ActrId` decoding and return `None`.
#[tokio::test]
async fn verify_credential_invalid_source_id_returns_none() {
    let sk = signing_key(7);
    let actr = test_actr_id(105);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let credential = make_valid_credential(&sk, &actr, future_ts(), 1);

    let bad_source_id = b"\xFF\xFF\xFF\xFF"; // Invalid protobuf.

    assert!(
        WebSocketGate::verify_credential(&credential, bad_source_id, &ctx)
            .await
            .is_none()
    );
}

/// When `key_id` is missing from cache and signaling returns an error, return `None`.
#[tokio::test]
async fn verify_credential_unknown_key_id_returns_none() {
    let sk = signing_key(8);
    let actr = test_actr_id(106);
    // `key_id=99` is not in cache, so `NullSignaling` returns an error.
    let cache = IssuerKeyCache::new();
    let local_credential = AIdCredential {
        key_id: 1,
        claims: bytes::Bytes::new(),
        signature: bytes::Bytes::from(vec![0u8; 64]),
    };
    let ctx = WsAuthContext {
        issuer_key_cache: cache,
        actr_id: test_actr_id(999),
        credential_state: crate::lifecycle::CredentialState::new(local_credential, None, None),
        signaling_client: Arc::new(NullSignaling),
        peer_types: PeerTypes::default(),
    };

    let credential = make_valid_credential(&sk, &actr, future_ts(), 99); // `key_id=99` does not exist.
    let source_bytes = actr_protocol::prost::Message::encode_to_vec(&actr);

    assert!(
        WebSocketGate::verify_credential(&credential, &source_bytes, &ctx)
            .await
            .is_none()
    );
}

// ─── handle_envelope routing logic ───────────────────────────────────────

struct CapturingMailbox {
    enqueue_count: AtomicUsize,
    last_priority: std::sync::Mutex<Option<MessagePriority>>,
    last_from_type: std::sync::Mutex<Option<Vec<u8>>>,
    last_peer_context: std::sync::Mutex<Option<Vec<u8>>>,
}

impl CapturingMailbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            enqueue_count: AtomicUsize::new(0),
            last_priority: std::sync::Mutex::new(None),
            last_from_type: std::sync::Mutex::new(None),
            last_peer_context: std::sync::Mutex::new(None),
        })
    }
}

#[async_trait]
impl Mailbox for CapturingMailbox {
    async fn enqueue(
        &self,
        from: Vec<u8>,
        from_type: Option<Vec<u8>>,
        payload: Vec<u8>,
        priority: MessagePriority,
    ) -> StorageResult<Uuid> {
        self.enqueue_with_context(from, from_type, None, payload, priority)
            .await
    }

    async fn enqueue_with_context(
        &self,
        _from: Vec<u8>,
        from_type: Option<Vec<u8>>,
        peer_context: Option<Vec<u8>>,
        _payload: Vec<u8>,
        priority: MessagePriority,
    ) -> StorageResult<Uuid> {
        self.enqueue_count.fetch_add(1, Ordering::SeqCst);
        *self.last_priority.lock().unwrap() = Some(priority);
        *self.last_from_type.lock().unwrap() = from_type;
        *self.last_peer_context.lock().unwrap() = peer_context;
        Ok(Uuid::new_v4())
    }
    async fn dequeue(&self) -> StorageResult<Vec<MessageRecord>> {
        Ok(vec![])
    }
    async fn ack(&self, _: Uuid) -> StorageResult<()> {
        Ok(())
    }
    async fn status(&self) -> StorageResult<MailboxStats> {
        Ok(MailboxStats {
            queued_messages: 0,
            inflight_messages: 0,
            queued_by_priority: Default::default(),
        })
    }
}

fn make_rpc_envelope(request_id: &str) -> RpcEnvelope {
    RpcEnvelope {
        request_id: request_id.to_string(),
        route_key: "test".to_string(),
        payload: Some(bytes::Bytes::from("hello")),
        error: None,
        direction: Some(actr_protocol::Direction::Request as i32),
        timeout_ms: 5000,
        ..Default::default()
    }
}

fn empty_pending() -> crate::transport::correlation::PendingRequestsMap {
    std::sync::Arc::new(crate::transport::correlation::RpcCorrelation::new())
}

/// Insert an inbound-sink entry for `peer` with a verified
/// secure cell. Tests that need a different state construct the tuple inline.
async fn insert_sink_entry(inbound_sinks: &InboundSinkMap, peer: &ActrId, sink: WsSink) {
    inbound_sinks.write().await.insert(
        peer.clone(),
        (
            sink,
            SecureCell::new_verified(crate::transport::secure_channel::test_context(1)),
        ),
    );
}

#[tokio::test]
async fn finish_lane_task_last_lane_removes_sink_and_fires_disconnect() {
    let peer = test_actr_id(298);
    let active_lanes = Arc::new(AtomicUsize::new(1));
    let inbound_sinks: InboundSinkMap = Arc::new(RwLock::new(HashMap::new()));
    insert_sink_entry(
        &inbound_sinks,
        &peer,
        Arc::new(tokio::sync::Mutex::new(None)),
    )
    .await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let hook: HookCallback = Arc::new(move |event| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send(event);
        })
    });

    let expected_sink = inbound_sinks.read().await.get(&peer).unwrap().0.clone();
    WebSocketGate::finish_lane_task(
        active_lanes.clone(),
        Some(peer.clone()),
        Some(hook),
        inbound_sinks.clone(),
        expected_sink,
        PeerTypes::default(),
    )
    .await;

    assert_eq!(active_lanes.load(Ordering::SeqCst), 0);
    assert!(!inbound_sinks.read().await.contains_key(&peer));

    let event = rx.recv().await.expect("disconnect hook should fire");
    assert!(matches!(
        event,
        HookEvent::WebSocketDisconnected { peer_id } if peer_id == peer
    ));
}

#[tokio::test]
async fn finish_lane_task_non_last_lane_keeps_sink_and_skips_disconnect() {
    let peer = test_actr_id(299);
    let active_lanes = Arc::new(AtomicUsize::new(2));
    let inbound_sinks: InboundSinkMap = Arc::new(RwLock::new(HashMap::new()));
    insert_sink_entry(
        &inbound_sinks,
        &peer,
        Arc::new(tokio::sync::Mutex::new(None)),
    )
    .await;

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_for_hook = hook_calls.clone();
    let hook: HookCallback = Arc::new(move |event| {
        let hook_calls = hook_calls_for_hook.clone();
        Box::pin(async move {
            if matches!(event, HookEvent::WebSocketDisconnected { .. }) {
                hook_calls.fetch_add(1, Ordering::SeqCst);
            }
        })
    });

    let expected_sink = inbound_sinks.read().await.get(&peer).unwrap().0.clone();
    WebSocketGate::finish_lane_task(
        active_lanes.clone(),
        Some(peer.clone()),
        Some(hook),
        inbound_sinks.clone(),
        expected_sink,
        PeerTypes::default(),
    )
    .await;

    assert_eq!(active_lanes.load(Ordering::SeqCst), 1);
    assert!(inbound_sinks.read().await.contains_key(&peer));
    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn spawn_connection_tasks_get_lane_failure_removes_sink_and_fires_disconnect() {
    let peer = test_actr_id(300);
    let source_id = actr_protocol::prost::Message::encode_to_vec(&peer);
    let inbound_sinks: InboundSinkMap = Arc::new(RwLock::new(HashMap::new()));
    let peer_types = PeerTypes::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let hook: HookCallback = Arc::new(move |event| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send(event);
        })
    });

    WebSocketGate::spawn_connection_tasks(
        crate::wire::websocket::connection::WebSocketConnection::new("ws://127.0.0.1:0".into()),
        source_id,
        test_actr_type(),
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        CapturingMailbox::new(),
        Some(hook),
        inbound_sinks.clone(),
        true,
        None,
        peer_types.clone(),
    )
    .await;

    let disconnected_peer = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let event = rx
                .recv()
                .await
                .expect("disconnect hook should fire before channel closes");
            if let HookEvent::WebSocketDisconnected { peer_id } = event {
                break peer_id;
            }
        }
    })
    .await
    .expect("get_lane failure should finish lane tasks and fire disconnect");

    assert_eq!(disconnected_peer, peer);
    assert!(!inbound_sinks.read().await.contains_key(&peer));
    assert_eq!(
        peer_types.get(&peer),
        None,
        "the closed connection no longer holds the peer's type"
    );
}

#[tokio::test]
async fn verified_websocket_request_persists_its_actual_channel_context() {
    let mailbox = CapturingMailbox::new();
    let peer = test_actr_id(401);
    let context = Arc::new(VerifiedPeerContext {
        local_actr_id: test_actr_id(999),
        peer_actr_id: peer.clone(),
        peer_actr_type: test_actr_type(),
        peer_member: "member".into(),
        peer_client_key: "client-key".into(),
        peer_role: "owner".into(),
        peer_actr_public_key: vec![1],
        channel_id: "channel-2".into(),
        channel_generation: 2,
        transcript_digest: vec![2],
        local_runtime_instance_id: "local-runtime".into(),
        peer_runtime_instance_id: "peer-runtime".into(),
        peer_credential_expires_at_epoch_secs: u64::MAX,
        current_policy_binding: vec![3],
        current_state_binding: vec![4],
    });
    let envelope = make_rpc_envelope("verified-context");
    let data = bytes::Bytes::from(actr_protocol::prost::Message::encode_to_vec(&envelope));

    WebSocketGate::handle_envelope_with_context(
        envelope,
        actr_protocol::prost::Message::encode_to_vec(&peer),
        None,
        Some(context.clone()),
        data,
        PayloadType::RpcReliable,
        empty_pending(),
        mailbox.clone(),
    )
    .await;

    assert_eq!(mailbox.enqueue_count.load(Ordering::SeqCst), 1);
    let stored = mailbox.last_peer_context.lock().unwrap().clone().unwrap();
    let stored: VerifiedPeerContext = serde_json::from_slice(&stored).unwrap();
    assert_eq!(&stored, context.as_ref());
    assert_eq!(stored.channel_generation, 2);
}

/// RPC request with no pending entry should go to the mailbox with normal priority.
#[tokio::test]
async fn handle_envelope_request_goes_to_mailbox_with_normal_priority() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let envelope = make_rpc_envelope("req-1");
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![1u8, 2, 3],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    assert_eq!(mailbox.enqueue_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        *mailbox.last_priority.lock().unwrap(),
        Some(MessagePriority::Normal)
    );
}

/// `RpcSignal` should go to the mailbox with high priority.
#[tokio::test]
async fn handle_envelope_rpc_signal_uses_high_priority() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let envelope = make_rpc_envelope("sig-1");
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcSignal,
        pending,
        mailbox.clone(),
    )
    .await;

    assert_eq!(mailbox.enqueue_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        *mailbox.last_priority.lock().unwrap(),
        Some(MessagePriority::High)
    );
}

/// Missing `direction` is invalid in the current wire protocol.
#[tokio::test]
async fn handle_envelope_missing_direction_is_dropped_not_enqueued() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let mut envelope = make_rpc_envelope("missing-direction");
    envelope.direction = None;
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    assert_eq!(
        mailbox.enqueue_count.load(Ordering::SeqCst),
        0,
        "missing WS direction must be dropped"
    );
}

/// `DIRECTION_UNSPECIFIED` is only the protobuf default sentinel.
#[tokio::test]
async fn handle_envelope_unspecified_direction_is_dropped_not_enqueued() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let mut envelope = make_rpc_envelope("unspecified-direction");
    envelope.direction = Some(actr_protocol::Direction::Unspecified as i32);
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    assert_eq!(
        mailbox.enqueue_count.load(Ordering::SeqCst),
        0,
        "Unspecified WS direction must be dropped"
    );
}

/// Unknown `direction` values are invalid rather than legacy fallback.
#[tokio::test]
async fn handle_envelope_unknown_direction_is_dropped_not_enqueued() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let mut envelope = make_rpc_envelope("unknown-direction");
    envelope.direction = Some(99);
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    assert_eq!(
        mailbox.enqueue_count.load(Ordering::SeqCst),
        0,
        "unknown WS direction must be dropped"
    );
}

/// An explicit Tell must be enqueued for dispatch like a Request, and must
/// not consume any pending entry.
#[tokio::test]
async fn handle_envelope_tell_direction_is_enqueued() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let _rx = pending
        .register("tell-ws-1".to_string(), test_actr_id(11))
        .into_receiver();

    let mut envelope = make_rpc_envelope("tell-ws-1");
    envelope.direction = Some(actr_protocol::Direction::Tell as i32);
    envelope.timeout_ms = 0;
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending.clone(),
        mailbox.clone(),
    )
    .await;

    assert_eq!(
        mailbox.enqueue_count.load(Ordering::SeqCst),
        1,
        "explicit WS Tell must be enqueued for dispatch"
    );
    assert!(
        matches!(
            pending.complete("tell-ws-1", Ok(bytes::Bytes::new())),
            crate::transport::correlation::CompleteOutcome::Completed
        ),
        "explicit WS Tell must not consume the pending entry"
    );
}

/// RPC response with a matching pending request should wake the waiter and not enter the mailbox.
#[tokio::test]
async fn handle_envelope_response_resolves_pending_not_mailbox() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let actr = test_actr_id(1);

    let rx = pending
        .register("req-2".to_string(), actr.clone())
        .into_receiver();

    let mut envelope = make_rpc_envelope("req-2");
    envelope.payload = Some(bytes::Bytes::from("response-payload"));
    envelope.direction = Some(actr_protocol::Direction::Response as i32);
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        actr_protocol::prost::Message::encode_to_vec(&actr),
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending.clone(),
        mailbox.clone(),
    )
    .await;

    assert_eq!(
        mailbox.enqueue_count.load(Ordering::SeqCst),
        0,
        "response must not go to mailbox"
    );
    let result = rx.await.expect("oneshot must be resolved");
    assert!(result.is_ok(), "response payload should resolve Ok");
}

/// A response carrying both payload and error should send `Err(DecodeFailure)` to the waiter.
#[tokio::test]
async fn handle_envelope_response_both_payload_and_error_gives_decode_failure() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let actr = test_actr_id(2);
    let rx = pending
        .register("req-3".to_string(), actr.clone())
        .into_receiver();

    let mut envelope = make_rpc_envelope("req-3");
    envelope.payload = Some(bytes::Bytes::from("x"));
    envelope.direction = Some(actr_protocol::Direction::Response as i32);
    envelope.error = Some(actr_protocol::ErrorResponse {
        code: 500,
        message: "err".to_string(),
    });
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        actr_protocol::prost::Message::encode_to_vec(&actr),
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    let result = rx.await.unwrap();
    assert!(
        matches!(result, Err(actr_protocol::ActrError::DecodeFailure(_))),
        "both payload+error should produce DecodeFailure: {result:?}"
    );
}

/// A response carrying only `error` and no payload should send `Err(Unavailable)` to the waiter.
#[tokio::test]
async fn handle_envelope_response_error_only_gives_unavailable() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let actr = test_actr_id(3);
    let rx = pending
        .register("req-4".to_string(), actr.clone())
        .into_receiver();

    let mut envelope = make_rpc_envelope("req-4");
    envelope.payload = None;
    envelope.direction = Some(actr_protocol::Direction::Response as i32);
    envelope.error = Some(actr_protocol::ErrorResponse {
        code: 503,
        message: "unavailable".to_string(),
    });
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        actr_protocol::prost::Message::encode_to_vec(&actr),
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    let result = rx.await.unwrap();
    assert!(
        matches!(result, Err(actr_protocol::ActrError::Unavailable(_))),
        "error-only response should produce Unavailable: {result:?}"
    );
    assert_eq!(mailbox.enqueue_count.load(Ordering::SeqCst), 0);
}

/// After response handling, the matching pending entry should be removed.
#[tokio::test]
async fn handle_envelope_response_removes_pending_entry() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let actr = test_actr_id(4);
    let _rx = pending
        .register("req-5".to_string(), actr.clone())
        .into_receiver();

    let mut envelope = make_rpc_envelope("req-5");
    envelope.direction = Some(actr_protocol::Direction::Response as i32);
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        actr_protocol::prost::Message::encode_to_vec(&actr),
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending.clone(),
        mailbox,
    )
    .await;

    assert!(
        matches!(
            pending.complete("req-5", Ok(bytes::Bytes::new())),
            crate::transport::correlation::CompleteOutcome::Orphan
        ),
        "pending entry must be removed after response"
    );
}

/// An explicit Response whose pending entry was already removed (caller
/// timed out) must NOT be enqueued as a new request — the #255 fix.
#[tokio::test]
async fn handle_envelope_explicit_response_with_no_pending_is_dropped_not_enqueued() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();

    let mut envelope = make_rpc_envelope("late-1");
    envelope.direction = Some(actr_protocol::Direction::Response as i32);
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    assert_eq!(
        mailbox.enqueue_count.load(Ordering::SeqCst),
        0,
        "orphan late response must not be enqueued as a new request"
    );
}

/// An explicit Request is enqueued even when a pending entry happens to
/// exist for the same request_id — direction wins over pending inference.
#[tokio::test]
async fn handle_envelope_explicit_request_always_enqueues() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    // A stale pending entry with the same id must NOT divert an explicit
    // request into the response path, and must not be consumed.
    let _rx = pending
        .register("req-stale".to_string(), test_actr_id(9))
        .into_receiver();

    let mut envelope = make_rpc_envelope("req-stale");
    envelope.direction = Some(actr_protocol::Direction::Request as i32);
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        vec![],
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending.clone(),
        mailbox.clone(),
    )
    .await;

    assert_eq!(
        mailbox.enqueue_count.load(Ordering::SeqCst),
        1,
        "explicit Request must be enqueued"
    );
    assert!(
        matches!(
            pending.complete("req-stale", Ok(bytes::Bytes::new())),
            crate::transport::correlation::CompleteOutcome::Completed
        ),
        "explicit Request must not consume the pending entry"
    );
}

/// An explicit Response with a matching pending entry still wakes the
/// caller — direction routing preserves the response fast path.
#[tokio::test]
async fn handle_envelope_explicit_response_with_pending_wakes_caller() {
    let mailbox = CapturingMailbox::new();
    let pending = empty_pending();
    let actr = test_actr_id(7);
    let rx = pending
        .register("req-resp".to_string(), actr.clone())
        .into_receiver();

    let mut envelope = make_rpc_envelope("req-resp");
    envelope.payload = Some(bytes::Bytes::from("resp"));
    envelope.direction = Some(actr_protocol::Direction::Response as i32);
    let data = actr_protocol::prost::Message::encode_to_vec(&envelope);

    WebSocketGate::handle_envelope(
        envelope,
        actr_protocol::prost::Message::encode_to_vec(&actr),
        None,
        bytes::Bytes::from(data),
        PayloadType::RpcReliable,
        pending,
        mailbox.clone(),
    )
    .await;

    assert_eq!(mailbox.enqueue_count.load(Ordering::SeqCst), 0);
    let result = rx
        .await
        .expect("oneshot must be resolved for explicit Response");
    assert!(result.is_ok());
}

#[tokio::test]
async fn send_response_returns_false_for_unknown_peer() {
    // A gate with no inbound connections: send_response must return
    // Ok(false) (not an error) so callers can fall back to another transport.
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let sent = gate
        .send_response(&test_actr_id(1), RpcEnvelope::default())
        .await
        .unwrap();
    assert!(!sent, "unknown peer should yield Ok(false)");
}

#[tokio::test]
async fn send_response_returns_false_when_sink_is_none() {
    // A peer entry exists but its sink slot is None (connection dropped its
    // write-half): send_response must return Ok(false), not error.
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    // Insert a None sink for the peer.
    let peer = test_actr_id(2);
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(None));
    insert_sink_entry(&gate.inbound_sinks, &peer, sink).await;
    let sent = gate
        .send_response(&peer, RpcEnvelope::default())
        .await
        .unwrap();
    assert!(!sent, "None sink should yield Ok(false)");
}

// ─── start_receive_loop: admission and termination ───────────────────────

/// Hook probe for receive-loop tests.
///
/// `WebSocketConnectStart` fires for every inbound connection *before*
/// verification, so awaiting N of them proves the loop consumed N
/// connections — that is how these tests pin `continue` (keep serving)
/// versus `break` (stop serving) without any timing assumption.
/// `WebSocketConnected` fires only from `spawn_connection_tasks`, i.e. only
/// on the admitted path, so it is the discriminator between accept and
/// reject.
struct HookProbe {
    connect_start: mpsc::UnboundedReceiver<ActrId>,
    connected: mpsc::UnboundedReceiver<ActrId>,
    connected_count: Arc<AtomicUsize>,
}

impl HookProbe {
    /// Await `n` `ConnectStart` peers. Hooks run in independent spawned
    /// tasks, so arrival order across connections is not guaranteed — the
    /// caller compares sets, not sequences.
    ///
    /// A loop that stopped serving simply never sends the remaining events,
    /// so this is bounded: the failure mode we are pinning must surface as a
    /// legible assertion, not as a hung test.
    async fn take_connect_starts(&mut self, n: usize) -> Vec<ActrId> {
        let mut seen = Vec::with_capacity(n);
        for i in 0..n {
            let peer = tokio::time::timeout(HOOK_TIMEOUT, self.connect_start.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "only {i} of {n} ConnectStart events arrived within {HOOK_TIMEOUT:?} — \
                         the receive loop stopped serving after a rejection"
                    )
                })
                .expect("hook channel must stay open while the gate is alive");
            seen.push(peer);
        }
        seen
    }

    /// Await one `WebSocketConnected` peer, bounded for the same reason.
    async fn take_connected(&mut self) -> ActrId {
        tokio::time::timeout(HOOK_TIMEOUT, self.connected.recv())
            .await
            .expect("a verified connection must fire WebSocketConnected")
            .expect("hook channel must stay open while the gate is alive")
    }
}

/// Bound on how long a hook event may take to arrive. Only ever elapses when
/// the event is never going to fire, so it gates failure legibility, not
/// timing sensitivity.
const HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn hook_probe() -> (HookCallback, HookProbe) {
    let (start_tx, connect_start) = mpsc::unbounded_channel();
    let (connected_tx, connected) = mpsc::unbounded_channel();
    let connected_count = Arc::new(AtomicUsize::new(0));
    let count_for_hook = connected_count.clone();

    let hook: HookCallback = Arc::new(move |event| {
        let start_tx = start_tx.clone();
        let connected_tx = connected_tx.clone();
        let count = count_for_hook.clone();
        Box::pin(async move {
            match event {
                HookEvent::WebSocketConnectStart { peer_id } => {
                    let _ = start_tx.send(peer_id);
                }
                HookEvent::WebSocketConnected { peer_id } => {
                    count.fetch_add(1, Ordering::SeqCst);
                    let _ = connected_tx.send(peer_id);
                }
                _ => {}
            }
        })
    });

    (
        hook,
        HookProbe {
            connect_start,
            connected,
            connected_count,
        },
    )
}

/// A started receive loop plus everything a test needs to drive and observe it.
struct RunningLoop {
    /// Kept alive so the gate (and its hook registration) outlives the loop.
    _gate: WebSocketGate,
    conn_tx: mpsc::Sender<InboundWsConn>,
    probe: HookProbe,
    /// Drops exactly when the loop task returns — see [`await_loop_exit`].
    mailbox: std::sync::Weak<CapturingMailbox>,
}

async fn start_loop(auth_ctx: Option<WsAuthContext>) -> RunningLoop {
    let (conn_tx, conn_rx) = mpsc::channel::<InboundWsConn>(8);
    let gate = WebSocketGate::new(
        conn_rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        auth_ctx,
    );
    let (hook, probe) = hook_probe();
    gate.set_hook_callback(hook);

    // The loop task is the sole owner of this mailbox once we drop ours, so
    // its `Weak` going dead is a precise, sleep-free signal that the task
    // returned.
    let mailbox = CapturingMailbox::new();
    let weak = Arc::downgrade(&mailbox);
    let as_dyn: Arc<dyn Mailbox> = mailbox.clone();
    drop(mailbox);

    gate.start_receive_loop(as_dyn)
        .await
        .expect("first start_receive_loop call must succeed");

    RunningLoop {
        _gate: gate,
        conn_tx,
        probe,
        mailbox: weak,
    }
}

/// Wait for the receive-loop task to terminate, observed through the drop of
/// the `Arc<dyn Mailbox>` it captured. The loop only releases it by returning,
/// which it only does once `conn_rx.recv()` yields `None`.
async fn await_loop_exit(mailbox: std::sync::Weak<CapturingMailbox>) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while mailbox.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("receive loop must exit once the connection channel closes");
}

/// A dialled-but-never-connected connection: enough to drive admission,
/// and its lane readers fail fast on `get_lane` if it is ever admitted.
fn unconnected_conn() -> WebSocketConnection {
    WebSocketConnection::new("ws://127.0.0.1:0".into())
}

#[tokio::test]
async fn start_receive_loop_is_single_shot() {
    let (_tx, rx) = mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );

    gate.start_receive_loop(CapturingMailbox::new())
        .await
        .expect("first call takes conn_rx");

    // conn_rx has been taken, so a second call cannot start a competing loop
    // that would silently steal half the inbound connections.
    let err = gate
        .start_receive_loop(CapturingMailbox::new())
        .await
        .expect_err("second call must fail");
    assert!(
        matches!(err, ActrError::Internal(ref msg) if msg.contains("already called")),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn receive_loop_exits_when_connection_channel_closes() {
    let running = start_loop(None).await;
    drop(running.conn_tx);
    await_loop_exit(running.mailbox).await;
}

#[tokio::test]
async fn receive_loop_rejects_every_connection_when_auth_ctx_missing() {
    // No auth context is a configuration error: the loop must refuse to admit
    // anyone rather than fall through to an unauthenticated fast path.
    let mut running = start_loop(None).await;
    let peers = [test_actr_id(401), test_actr_id(402)];

    for peer in &peers {
        let source_id = actr_protocol::prost::Message::encode_to_vec(peer);
        running
            .conn_tx
            .send((unconnected_conn(), source_id, None))
            .await
            .expect("loop must be consuming connections");
    }

    // Two ConnectStart events prove the loop kept serving after the first
    // rejection instead of breaking out.
    let started = running.probe.take_connect_starts(peers.len()).await;
    for peer in &peers {
        assert!(
            started.contains(peer),
            "every inbound connection must fire ConnectStart, missing {peer}"
        );
    }

    drop(running.conn_tx);
    await_loop_exit(running.mailbox).await;

    assert_eq!(
        running.probe.connected_count.load(Ordering::SeqCst),
        0,
        "no connection may be admitted without an auth context"
    );
}

#[tokio::test]
async fn receive_loop_rejects_connection_without_credential_and_keeps_serving() {
    let sk = signing_key(11);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let mut running = start_loop(Some(ctx)).await;
    let peers = [test_actr_id(411), test_actr_id(412)];

    for peer in &peers {
        let source_id = actr_protocol::prost::Message::encode_to_vec(peer);
        // No X-Actr-Credential header at all.
        running
            .conn_tx
            .send((unconnected_conn(), source_id, None))
            .await
            .expect("loop must be consuming connections");
    }

    let started = running.probe.take_connect_starts(peers.len()).await;
    for peer in &peers {
        assert!(
            started.contains(peer),
            "a rejected connection must not stop the loop, missing {peer}"
        );
    }

    drop(running.conn_tx);
    await_loop_exit(running.mailbox).await;

    assert_eq!(
        running.probe.connected_count.load(Ordering::SeqCst),
        0,
        "a credential-less connection must never be admitted"
    );
}

#[tokio::test]
async fn receive_loop_rejects_connection_with_tampered_credential() {
    let sk = signing_key(12);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let mut running = start_loop(Some(ctx)).await;

    let peer = test_actr_id(421);
    let mut credential = make_valid_credential(&sk, &peer, future_ts(), 1);
    let mut sig = credential.signature.to_vec();
    sig[0] ^= 0xFF;
    credential.signature = sig.into();

    let source_id = actr_protocol::prost::Message::encode_to_vec(&peer);
    running
        .conn_tx
        .send((unconnected_conn(), source_id, Some(credential)))
        .await
        .expect("loop must be consuming connections");

    assert_eq!(running.probe.take_connect_starts(1).await, vec![peer]);

    drop(running.conn_tx);
    await_loop_exit(running.mailbox).await;

    assert_eq!(
        running.probe.connected_count.load(Ordering::SeqCst),
        0,
        "a connection whose signature fails verification must not be admitted"
    );
}

/// A rejected connection must not leave its socket and receive loop running:
/// the gate closes the connection explicitly so an unauthenticated peer
/// cannot hold an unbounded number of open connections.
#[tokio::test]
async fn receive_loop_rejection_tears_down_the_socket() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let sk = signing_key(14);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let mut running = start_loop(Some(ctx)).await;

    let peer = test_actr_id(441);
    let mut credential = make_valid_credential(&sk, &peer, future_ts(), 1);
    let mut sig = credential.signature.to_vec();
    sig[0] ^= 0xFF;
    credential.signature = sig.into();

    // A real stream pair, so teardown is observable by the peer half.
    let (server_io, client_io) = tokio::io::duplex(1024);
    let server_stream = tokio_tungstenite::WebSocketStream::from_raw_socket(
        server_io,
        tokio_tungstenite::tungstenite::protocol::Role::Server,
        None,
    )
    .await;
    let mut client = tokio_tungstenite::WebSocketStream::from_raw_socket(
        client_io,
        tokio_tungstenite::tungstenite::protocol::Role::Client,
        None,
    )
    .await;
    let (sink, stream) = server_stream.split();
    let conn =
        crate::wire::websocket::connection::WebSocketConnection::from_parts(Box::pin(sink), stream);

    let source_id = actr_protocol::prost::Message::encode_to_vec(&peer);
    running
        .conn_tx
        .send((conn, source_id, Some(credential)))
        .await
        .expect("loop must be consuming connections");
    assert_eq!(running.probe.take_connect_starts(1).await, vec![peer]);

    // The peer observes a Close frame or stream end instead of an idle open
    // socket.
    let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) = client.next().await {}
    })
    .await;
    assert!(
        observed.is_ok(),
        "a rejected connection must be torn down, not left open"
    );

    drop(running.conn_tx);
    await_loop_exit(running.mailbox).await;
}

/// Positive control for the three rejection tests above: with the same
/// harness, a correctly signed credential *is* admitted and does fire
/// `WebSocketConnected`. Without this, a bug that silently stopped firing
/// `Connected` would make every rejection test pass vacuously.
#[tokio::test]
async fn receive_loop_admits_verified_connection() {
    let sk = signing_key(13);
    let ctx = make_auth_ctx(&sk, 1, test_actr_id(999)).await;
    let mut running = start_loop(Some(ctx)).await;

    let peer = test_actr_id(431);
    let credential = make_valid_credential(&sk, &peer, future_ts(), 1);
    let source_id = actr_protocol::prost::Message::encode_to_vec(&peer);

    running
        .conn_tx
        .send((unconnected_conn(), source_id, Some(credential)))
        .await
        .expect("loop must be consuming connections");

    assert_eq!(running.probe.take_connected().await, peer);
}

// ── send_response secure gate (RFC-0563 re-review) ──────────────────────

/// A non-sendable session must allow another route without writing any bytes.
#[tokio::test]
async fn send_response_falls_back_before_sending_when_channel_not_ready() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let peer = test_actr_id(310);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    let sink = futures_util::sink::unfold((), move |(), _: WsMessage| {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok::<_, tokio_tungstenite::tungstenite::Error>(())
        }
    });
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(Some(Box::pin(sink))));
    gate.inbound_sinks.write().await.insert(
        peer.clone(),
        (sink, SecureCell::new(SecureChannelState::Handshaking)),
    );

    let result = gate.send_response(&peer, RpcEnvelope::default()).await;
    assert!(
        matches!(result, Ok(false)),
        "expected fallback, got {result:?}"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    // Registration is kept: the session is alive and may become sendable.
    assert!(gate.inbound_sinks.read().await.contains_key(&peer));
}

#[tokio::test]
async fn send_response_strict_cell_rejects_unverified_channel_without_writing() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let peer = test_actr_id(316);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    let sink = futures_util::sink::unfold((), move |(), _: WsMessage| {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok::<_, tokio_tungstenite::tungstenite::Error>(())
        }
    });
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(Some(Box::pin(sink))));
    gate.inbound_sinks.write().await.insert(
        peer.clone(),
        (sink, SecureCell::new(SecureChannelState::New)),
    );

    let result = gate.send_response(&peer, RpcEnvelope::default()).await;
    assert!(
        matches!(result, Ok(false)),
        "strict New is not Verified and must fall back: {result:?}"
    );
    assert_eq!(
        writes.load(Ordering::SeqCst),
        0,
        "no application response may reach the raw WebSocket sink before Verified"
    );
    assert!(gate.inbound_sinks.read().await.contains_key(&peer));
}

#[tokio::test]
async fn send_response_preserves_uncertain_sink_errors() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let peer = test_actr_id(312);
    let sink = futures_util::sink::unfold((), |(), _: WsMessage| async {
        Err::<(), _>(tokio_tungstenite::tungstenite::Error::ConnectionClosed)
    });
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(Some(Box::pin(sink))));
    insert_sink_entry(&gate.inbound_sinks, &peer, sink).await;
    assert!(matches!(
        gate.send_response(&peer, RpcEnvelope::default()).await,
        Err(ActrError::Unavailable(_))
    ));
}

#[tokio::test]
async fn send_response_falls_back_if_session_closes_while_waiting_for_sink() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let peer = test_actr_id(313);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    let sink = futures_util::sink::unfold((), move |(), _: WsMessage| {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok::<_, tokio_tungstenite::tungstenite::Error>(())
        }
    });
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(Some(Box::pin(sink))));
    let secure = SecureCell::new_verified(crate::transport::secure_channel::test_context(1));
    gate.inbound_sinks
        .write()
        .await
        .insert(peer.clone(), (sink.clone(), secure.clone()));
    let _guard = sink.lock().await;
    let response = gate.send_response(&peer, RpcEnvelope::default());
    tokio::pin!(response);
    assert!(futures_util::poll!(response.as_mut()).is_pending());
    secure.drive_terminal(SecureChannelState::Closed);
    let result = tokio::time::timeout(Duration::from_secs(1), response)
        .await
        .expect("terminal state must wake the response");
    assert!(
        matches!(result, Ok(false)),
        "expected fallback, got {result:?}"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn send_response_keeps_an_inflight_write_uncertain_on_close() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let peer = test_actr_id(314);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    let sink = futures_util::sink::unfold((), move |(), _: WsMessage| {
        observed.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<Result<(), tokio_tungstenite::tungstenite::Error>>()
    });
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(Some(Box::pin(sink))));
    let secure = SecureCell::new_verified(crate::transport::secure_channel::test_context(1));
    gate.inbound_sinks
        .write()
        .await
        .insert(peer.clone(), (sink, secure.clone()));
    let response = gate.send_response(&peer, RpcEnvelope::default());
    tokio::pin!(response);
    assert!(futures_util::poll!(response.as_mut()).is_pending());
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    secure.drive_terminal(SecureChannelState::Closed);
    let result = tokio::time::timeout(Duration::from_secs(1), response)
        .await
        .expect("terminal state must wake the response");
    assert!(matches!(result, Err(ActrError::Unavailable(_))));
}

#[tokio::test]
async fn send_response_rechecks_sendability_after_acquiring_sink() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let peer = test_actr_id(315);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    let sink = futures_util::sink::unfold((), move |(), _: WsMessage| {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok::<_, tokio_tungstenite::tungstenite::Error>(())
        }
    });
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(Some(Box::pin(sink))));
    let secure = SecureCell::new_verified(crate::transport::secure_channel::test_context(1));
    gate.inbound_sinks
        .write()
        .await
        .insert(peer.clone(), (sink.clone(), secure.clone()));
    let guard = sink.lock().await;
    let response = gate.send_response(&peer, RpcEnvelope::default());
    tokio::pin!(response);
    assert!(futures_util::poll!(response.as_mut()).is_pending());
    assert!(secure.set_state_validated(SecureChannelState::Verified, SecureChannelState::Rekeying));
    drop(guard);
    let result = tokio::time::timeout(Duration::from_secs(1), response)
        .await
        .expect("response must wake after the sink is released");
    assert!(
        matches!(result, Ok(false)),
        "expected fallback, got {result:?}"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

/// A terminal session must drop the registration and report "no inbound
/// connection" so the caller falls back to another transport.
#[tokio::test]
async fn send_response_terminal_state_removes_registration() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<InboundWsConn>(1);
    let gate = WebSocketGate::new(
        rx,
        empty_pending(),
        Arc::new(DataChunkRegistry::new()),
        None,
    );
    let peer = test_actr_id(311);
    let sink: WsSink = Arc::new(tokio::sync::Mutex::new(None));
    gate.inbound_sinks.write().await.insert(
        peer.clone(),
        (sink, SecureCell::new(SecureChannelState::Closed)),
    );

    let sent = gate
        .send_response(&peer, RpcEnvelope::default())
        .await
        .expect("terminal session should yield Ok(false), not an error");
    assert!(!sent);
    assert!(
        !gate.inbound_sinks.read().await.contains_key(&peer),
        "terminal session registration must be removed"
    );
}
