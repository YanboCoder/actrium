use super::*;
use crate::issuer_client::ActrKeySigner as _;
use crate::lifecycle::credential_manager::{CredentialManager, RegistrationContext};
use actr_protocol::{TurnCredential, register_response};
use actr_relay_security::{CERTIFICATE_DOMAIN, Certificate, IdentityClaims, signing_bytes};
use ed25519_dalek::Signer;

#[tokio::test]
async fn certified_identity_enrolls_actr_certificate_from_issuer() {
    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-1"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("2.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let now = now_secs();
    let issuer_signing = SigningKey::from_bytes(&[7; 32]);
    let issuer_public = IssuerKey {
        key_id: 1,
        public_key: issuer_signing.verifying_key().to_bytes(),
        expires_at: now + 600,
    };
    let mut server = mockito::Server::new_async().await;
    let response_issuer = issuer_public.clone();
    let response_type = actr_type.clone();
    let response_signer = signer.clone();
    let response_realm = realm.clone();
    let response_issuer_signing = issuer_signing.clone();
    let mock = server
        .mock("POST", "/relay-identity")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(move |request| {
            let enrollment: IdentityRequest =
                serde_json::from_slice(request.body().unwrap()).unwrap();
            let actr_enrollment = enrollment.actr.clone().expect("Actr enrollment");
            let relay_claims = serde_json::to_vec(&IdentityClaims {
                domain: CERTIFICATE_DOMAIN.into(),
                endpoint: enrollment.endpoint.clone(),
                actr_type: response_type.to_string_repr(),
                client_key: "fixture-client".into(),
                public_key: enrollment.public_key,
                admission_commitment: enrollment.admission_commitment,
                expires_at: now + 120,
            })
            .unwrap();
            let signature = response_issuer_signing
                .sign(&signing_bytes(&relay_claims))
                .to_bytes()
                .to_vec();
            let actr_claims = ActrChannelClaims {
                realm: response_realm.clone(),
                actr_id: enrollment.endpoint.clone(),
                actr_type: response_type.to_string_repr(),
                member: "member-1".into(),
                client_key: "fixture-client".into(),
                role: "owner".into(),
                actr_public_key: response_signer.public_key(),
                noise_public_key: enrollment.public_key,
                actr_credential_digest: actr_enrollment.actr_credential_digest,
                policy_digest: actr_enrollment.policy_digest,
                actr_state_digest: actr_enrollment.actr_state_digest,
                issuer: response_realm.clone(),
                provider: "provider.example".into(),
                audience: ACTR_CHANNEL_AUDIENCE.into(),
                expires_at: now + 120,
                runtime_instance_id: actr_enrollment.runtime_instance_id,
            };
            let actr_certificate =
                ActrChannelCertificate::issue(&actr_claims, 1, &response_issuer_signing).unwrap();
            serde_json::to_vec(&IssuedIdentity {
                certificate: Certificate {
                    key_id: 1,
                    claims: relay_claims,
                    signature,
                },
                issuer: response_issuer.clone(),
                actr_certificate: Some(actr_certificate),
            })
            .unwrap()
        })
        .expect(1)
        .create_async()
        .await;

    let claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now + 600,
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[0; 64]),
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
    snapshot.credential = credential;
    snapshot.renewal_token = bytes::Bytes::from_static(&[3; 32]);
    let session = SessionState::new(snapshot);
    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let client = RelayClient::new(
        "ws://unused".into(),
        server.url(),
        None,
        session,
        gate,
        CancellationToken::new(),
        Some(root.path().to_path_buf()),
        Some("tab-1".into()),
        None,
    );

    let (_, actr) = client
        .certified_identity(&endpoint, &[3; 32])
        .await
        .unwrap();
    assert_eq!(actr.claims().actr_id, endpoint);
    assert_eq!(actr.actr_public_key(), &signer.public_key());
    assert_eq!(
        actr.claims().runtime_instance_id,
        client.runtime_instance_id
    );
    let (_, cached) = client
        .certified_identity(&endpoint, &[3; 32])
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&cached, &actr));
    mock.assert_async().await;
}

#[tokio::test]
async fn certified_identity_fails_closed_when_issuer_omits_actr_certificate() {
    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-1"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("2.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let now = now_secs();
    let issuer_signing = SigningKey::from_bytes(&[7; 32]);
    let issuer_public = IssuerKey {
        key_id: 1,
        public_key: issuer_signing.verifying_key().to_bytes(),
        expires_at: now + 600,
    };
    let mut server = mockito::Server::new_async().await;
    let response_type = actr_type.clone();
    let mock = server
        .mock("POST", "/relay-identity")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(move |request| {
            let enrollment: IdentityRequest =
                serde_json::from_slice(request.body().unwrap()).unwrap();
            let relay_claims = serde_json::to_vec(&IdentityClaims {
                domain: CERTIFICATE_DOMAIN.into(),
                endpoint: enrollment.endpoint.clone(),
                actr_type: response_type.to_string_repr(),
                client_key: "fixture-client".into(),
                public_key: enrollment.public_key,
                admission_commitment: enrollment.admission_commitment,
                expires_at: now + 120,
            })
            .unwrap();
            let signature = issuer_signing
                .sign(&signing_bytes(&relay_claims))
                .to_bytes()
                .to_vec();
            serde_json::to_vec(&IssuedIdentity {
                certificate: Certificate {
                    key_id: 1,
                    claims: relay_claims,
                    signature,
                },
                issuer: issuer_public.clone(),
                actr_certificate: None,
            })
            .unwrap()
        })
        .expect(1)
        .create_async()
        .await;

    let claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now + 600,
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[0; 64]),
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
    snapshot.credential = credential;
    snapshot.renewal_token = bytes::Bytes::from_static(&[3; 32]);
    let session = SessionState::new(snapshot);
    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let client = RelayClient::new(
        "ws://unused".into(),
        server.url(),
        None,
        session,
        gate,
        CancellationToken::new(),
        Some(root.path().to_path_buf()),
        Some("tab-1".into()),
        None,
    );

    let result = client.certified_identity(&endpoint, &[3; 32]).await;
    assert!(matches!(result, Err(NetworkError::ConnectionError(message))
        if message.contains("did not return an Actr channel certificate")));
    mock.assert_async().await;
}

#[tokio::test]
async fn certified_identity_heals_unbound_actr_key_via_reissue() {
    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-1"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("2.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let now = now_secs();
    let issuer_signing = SigningKey::from_bytes(&[7; 32]);
    let issuer_public = IssuerKey {
        key_id: 1,
        public_key: issuer_signing.verifying_key().to_bytes(),
        expires_at: now + 600,
    };
    let mut server = mockito::Server::new_async().await;

    // The Issuer returns 403 for the first enrollment (Actr key not yet
    // bound), then serves the certificate once the client reissued its
    // credential. The requests are told apart by the renewal token: the
    // reissue response rotates it from [3; 32] to [4; 32].
    let response_issuer = issuer_public.clone();
    let response_type = actr_type.clone();
    let response_signer = signer.clone();
    let response_realm = realm.clone();
    let response_issuer_signing = issuer_signing.clone();
    let issued_mock = server
        .mock(
            "POST",
            mockito::Matcher::Regex("/relay-identity".to_string()),
        )
        .match_body(mockito::Matcher::Regex(
            "\"renewal_token\":\\[4,".to_string(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(move |request| {
            let enrollment: IdentityRequest =
                serde_json::from_slice(request.body().unwrap()).unwrap();
            let actr_enrollment = enrollment.actr.clone().expect("Actr enrollment");
            let relay_claims = serde_json::to_vec(&IdentityClaims {
                domain: CERTIFICATE_DOMAIN.into(),
                endpoint: enrollment.endpoint.clone(),
                actr_type: response_type.to_string_repr(),
                client_key: "fixture-client".into(),
                public_key: enrollment.public_key,
                admission_commitment: enrollment.admission_commitment,
                expires_at: now + 120,
            })
            .unwrap();
            let signature = response_issuer_signing
                .sign(&signing_bytes(&relay_claims))
                .to_bytes()
                .to_vec();
            let actr_claims = ActrChannelClaims {
                realm: response_realm.clone(),
                actr_id: enrollment.endpoint.clone(),
                actr_type: response_type.to_string_repr(),
                member: "member-1".into(),
                client_key: "fixture-client".into(),
                role: "owner".into(),
                actr_public_key: response_signer.public_key(),
                noise_public_key: enrollment.public_key,
                actr_credential_digest: actr_enrollment.actr_credential_digest,
                policy_digest: actr_enrollment.policy_digest,
                actr_state_digest: actr_enrollment.actr_state_digest,
                issuer: response_realm.clone(),
                provider: "provider.example".into(),
                audience: ACTR_CHANNEL_AUDIENCE.into(),
                expires_at: now + 120,
                runtime_instance_id: actr_enrollment.runtime_instance_id,
            };
            let actr_certificate =
                ActrChannelCertificate::issue(&actr_claims, 1, &response_issuer_signing).unwrap();
            serde_json::to_vec(&IssuedIdentity {
                certificate: Certificate {
                    key_id: 1,
                    claims: relay_claims,
                    signature,
                },
                issuer: response_issuer.clone(),
                actr_certificate: Some(actr_certificate),
            })
            .unwrap()
        })
        .expect(1)
        .create_async()
        .await;
    let rejected_mock = server
        .mock(
            "POST",
            mockito::Matcher::Regex("/relay-identity".to_string()),
        )
        .match_body(mockito::Matcher::Regex(
            "\"renewal_token\":\\[3,".to_string(),
        ))
        .with_status(403)
        .expect(1)
        .create_async()
        .await;

    let reissue_ok = actr_protocol::RegisterResponse {
        result: Some(register_response::Result::Success(
            register_response::RegisterOk {
                actr_id: local.clone(),
                credential: {
                    let claims = actr_protocol::IdentityClaims {
                        realm: realm.clone(),
                        actr_id: endpoint.clone(),
                        expires_at: now + 600,
                        protocol_version: 1,
                        issuer: realm.clone(),
                        provider: "provider.example".into(),
                        audience: "actr.signaling".into(),
                        actr_type: actr_type.clone(),
                        member: "member-1".into(),
                        client_key: "fixture-client".into(),
                        role: actr_protocol::MemberRole::Owner as i32,
                        development: Some(false),
                        actr_public_key: Some(signer.public_key().to_vec().into()),
                    };
                    actr_protocol::AIdCredential {
                        key_id: 1,
                        claims: claims.encode_to_vec().into(),
                        signature: bytes::Bytes::from_static(&[0; 64]),
                    }
                },
                turn_credential: TurnCredential {
                    protocol_version: 1,
                    realm: realm.clone(),
                    provider: "provider.example".to_string(),
                    audience: "actr.turn".to_string(),
                    username: format!("1000:{endpoint}"),
                    password: "turn-password".to_string(),
                    expires_at: now + 600,
                },
                credential_expires_at: Some(prost_types::Timestamp {
                    seconds: (now + 600) as i64,
                    nanos: 0,
                }),
                signaling_heartbeat_interval_secs: 30,
                signing_pubkey: bytes::Bytes::from(vec![1; 32]),
                signing_key_id: 1,
                renewal_token: Some(bytes::Bytes::from_static(&[4; 32])),
                renewal_token_expires_at: Some(prost_types::Timestamp {
                    seconds: (now + 1200) as i64,
                    nanos: 0,
                }),
            },
        )),
    };
    let reissue_mock = server
        .mock("POST", "/reissue")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(reissue_ok.encode_to_vec())
        .expect(1)
        .create_async()
        .await;

    let claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now + 600,
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[0; 64]),
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
    snapshot.credential = credential;
    snapshot.renewal_token = bytes::Bytes::from_static(&[3; 32]);
    let session = SessionState::new(snapshot);
    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let credential_manager = CredentialManager::new(
        session.clone(),
        RegistrationContext::linked_for_test(actr_protocol::RegisterRequest {
            realm: realm.clone(),
            actr_type: actr_type.clone(),
            ..Default::default()
        }),
        server.url(),
        None,
    );
    let client = RelayClient::new(
        "ws://unused".into(),
        server.url(),
        None,
        session,
        gate,
        CancellationToken::new(),
        Some(root.path().to_path_buf()),
        Some("tab-1".into()),
        Some(credential_manager),
    );

    let (_, actr) = client
        .certified_identity(&endpoint, &[3; 32])
        .await
        .unwrap();
    assert_eq!(actr.claims().actr_id, endpoint);
    assert_eq!(actr.claims().actr_credential_digest, {
        let snapshot = client.session.snapshot().await;
        actr_relay_security::actr_credential_digest(&snapshot.credential.encode_to_vec())
    });
    rejected_mock.assert_async().await;
    reissue_mock.assert_async().await;
    issued_mock.assert_async().await;
}

/// An enrollment rejection must name the stage and the HTTP status instead of
/// surfacing only "Relay channel closed", without leaking the request or
/// response bodies (issue #523).
#[tokio::test]
async fn actr_enrollment_rejection_reports_the_issuer_http_status() {
    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-1"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("2.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let now = now_secs();
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", "/relay-identity")
        .with_status(400)
        .with_body("unknown field `actr`, expected legacy fields only")
        .expect(1)
        .create_async()
        .await;
    let claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now + 600,
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[0; 64]),
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
    snapshot.credential = credential;
    snapshot.renewal_token = bytes::Bytes::from_static(&[3; 32]);
    let session = SessionState::new(snapshot);
    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let client = RelayClient::new(
        "ws://unused".into(),
        server.url(),
        None,
        session,
        gate,
        CancellationToken::new(),
        Some(root.path().to_path_buf()),
        Some("tab-1".into()),
        None,
    );

    let error = client
        .certified_identity(&endpoint, &[3; 32])
        .await
        .err()
        .expect("a rejected Actr enrollment must fail");
    let message = error.to_string();
    assert!(
        message.contains("Relay identity enrollment failed"),
        "the failure must name the enrollment stage: {message}"
    );
    assert!(
        message.contains("400 Bad Request"),
        "the failure must carry the Issuer status: {message}"
    );
    assert!(
        !message.contains("unknown field"),
        "the response body is not part of the error: {message}"
    );
    assert!(
        !message.contains("Relay channel closed"),
        "the generic closure hid the enrollment failure: {message}"
    );
    mock.assert_async().await;
}

/// A 403 enrollment triggers a credential reissue. When that reissue is also
/// rejected, the caller must still see the enrollment stage and the original
/// 403 instead of the healer's generic "Relay channel closed" (issue #523).
#[tokio::test]
async fn actr_enrollment_rejection_survives_a_failed_credential_reissue() {
    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-1"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("2.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let now = now_secs();
    let mut server = mockito::Server::new_async().await;
    let enrollment_mock = server
        .mock("POST", "/relay-identity")
        .with_status(403)
        .with_body("Actr key is not bound to this credential")
        .expect(1)
        .create_async()
        .await;
    let reissue_mock = server
        .mock("POST", "/reissue")
        .with_status(403)
        .with_body("reissue rejected")
        .expect(1)
        .create_async()
        .await;
    let claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now + 600,
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[0; 64]),
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
    snapshot.credential = credential;
    snapshot.renewal_token = bytes::Bytes::from_static(&[3; 32]);
    let session = SessionState::new(snapshot);
    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let credential_manager = CredentialManager::new(
        session.clone(),
        RegistrationContext::linked_for_test(actr_protocol::RegisterRequest {
            realm: realm.clone(),
            actr_type: actr_type.clone(),
            ..Default::default()
        }),
        server.url(),
        None,
    );
    let client = RelayClient::new(
        "ws://unused".into(),
        server.url(),
        None,
        session,
        gate,
        CancellationToken::new(),
        Some(root.path().to_path_buf()),
        Some("tab-1".into()),
        Some(credential_manager),
    );

    let error = client
        .certified_identity(&endpoint, &[3; 32])
        .await
        .err()
        .expect("an enrollment whose reissue also fails must fail");
    let message = error.to_string();
    assert!(
        message.contains("Relay identity enrollment failed"),
        "the failure must name the enrollment stage: {message}"
    );
    assert!(
        message.contains("403 Forbidden"),
        "the failure must carry the original enrollment status: {message}"
    );
    assert!(
        !message.contains("Relay channel closed"),
        "the failed reissue hid the enrollment rejection: {message}"
    );
    enrollment_mock.assert_async().await;
    reissue_mock.assert_async().await;
}

/// Issue #987: when the access credential expired during an outage while the
/// renewal token remains valid, `/relay-identity` returns HTTP 401. The relay
/// client must route that rejection through `MembershipController` (which
/// soft-renews and emits the wake signal that unparks `AuthRejected`
/// signaling), then immediately retry enrollment with the fresh credential.
#[tokio::test]
async fn certified_identity_recovers_expired_credential_on_401_and_wakes_signaling() {
    use crate::lifecycle::membership::{MembershipController, spawn_membership_controller};
    use actr_protocol::{RenewCredentialResponse, renew_credential_response};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-987"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("9.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let now = now_secs();
    let issuer_signing = SigningKey::from_bytes(&[91; 32]);
    let issuer_public = IssuerKey {
        key_id: 1,
        public_key: issuer_signing.verifying_key().to_bytes(),
        expires_at: now + 600,
    };

    let mut server = mockito::Server::new_async().await;

    // First `/relay-identity` carries initial token [3; 32] + expired credential -> 401.
    let expired_enrollment_mock = server
        .mock("POST", "/relay-identity")
        .match_body(mockito::Matcher::Regex(
            "\"renewal_token\":\\[3,".to_string(),
        ))
        .with_status(401)
        .with_body("secret-issuer-rejection-body-must-not-leak")
        .expect(1)
        .create_async()
        .await;

    // Soft `/renew` mints a live credential and rotates renewal token to [5; 32].
    let renewed_claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now + 600,
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let renewed_credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: renewed_claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[9; 64]),
    };
    let renew_resp = RenewCredentialResponse {
        result: Some(renew_credential_response::Result::Success(
            register_response::RegisterOk {
                actr_id: local.clone(),
                credential: renewed_credential.clone(),
                turn_credential: TurnCredential {
                    protocol_version: 1,
                    realm: realm.clone(),
                    provider: "provider.example".to_string(),
                    audience: "actr.turn".to_string(),
                    username: format!("{}:{endpoint}", now + 600),
                    password: "turn-password".to_string(),
                    expires_at: now + 600,
                },
                credential_expires_at: Some(prost_types::Timestamp {
                    seconds: (now + 600) as i64,
                    nanos: 0,
                }),
                signaling_heartbeat_interval_secs: 30,
                signing_pubkey: bytes::Bytes::from(vec![1; 32]),
                signing_key_id: 1,
                renewal_token: Some(bytes::Bytes::from_static(&[5; 32])),
                renewal_token_expires_at: Some(prost_types::Timestamp {
                    seconds: (now + 3600) as i64,
                    nanos: 0,
                }),
            },
        )),
    };
    let renew_mock = server
        .mock("POST", "/renew")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(renew_resp.encode_to_vec())
        .expect(1)
        .create_async()
        .await;

    let response_issuer = issuer_public.clone();
    let response_type = actr_type.clone();
    let response_signer = signer.clone();
    let response_realm = realm.clone();
    let response_issuer_signing = issuer_signing.clone();
    let renewed_enrollment_mock = server
        .mock("POST", "/relay-identity")
        .match_body(mockito::Matcher::Regex(
            "\"renewal_token\":\\[5,".to_string(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(move |request| {
            let enrollment: IdentityRequest =
                serde_json::from_slice(request.body().unwrap()).unwrap();
            let actr_enrollment = enrollment.actr.clone().expect("Actr enrollment");
            let relay_claims = serde_json::to_vec(&IdentityClaims {
                domain: CERTIFICATE_DOMAIN.into(),
                endpoint: enrollment.endpoint.clone(),
                actr_type: response_type.to_string_repr(),
                client_key: "fixture-client".into(),
                public_key: enrollment.public_key,
                admission_commitment: enrollment.admission_commitment,
                expires_at: now + 120,
            })
            .unwrap();
            let signature = response_issuer_signing
                .sign(&signing_bytes(&relay_claims))
                .to_bytes()
                .to_vec();
            let actr_claims = ActrChannelClaims {
                realm: response_realm.clone(),
                actr_id: enrollment.endpoint.clone(),
                actr_type: response_type.to_string_repr(),
                member: "member-1".into(),
                client_key: "fixture-client".into(),
                role: "owner".into(),
                actr_public_key: response_signer.public_key(),
                noise_public_key: enrollment.public_key,
                actr_credential_digest: actr_enrollment.actr_credential_digest,
                policy_digest: actr_enrollment.policy_digest,
                actr_state_digest: actr_enrollment.actr_state_digest,
                issuer: response_realm.clone(),
                provider: "provider.example".into(),
                audience: ACTR_CHANNEL_AUDIENCE.into(),
                expires_at: now + 120,
                runtime_instance_id: actr_enrollment.runtime_instance_id,
            };
            let actr_certificate =
                ActrChannelCertificate::issue(&actr_claims, 1, &response_issuer_signing).unwrap();
            serde_json::to_vec(&IssuedIdentity {
                certificate: Certificate {
                    key_id: 1,
                    claims: relay_claims,
                    signature,
                },
                issuer: response_issuer.clone(),
                actr_certificate: Some(actr_certificate),
            })
            .unwrap()
        })
        .expect(1)
        .create_async()
        .await;

    let expired_claims = actr_protocol::IdentityClaims {
        expires_at: now.saturating_sub(30),
        ..renewed_claims
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
    snapshot.credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: expired_claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[1; 64]),
    };
    snapshot.credential_expires_at = prost_types::Timestamp {
        seconds: now.saturating_sub(30) as i64,
        nanos: 0,
    };
    snapshot.renewal_token = bytes::Bytes::from_static(&[3; 32]);
    snapshot.renewal_token_expires_at = prost_types::Timestamp {
        seconds: (now + 3600) as i64,
        nanos: 0,
    };
    let session = SessionState::new(snapshot);
    let credential_manager = CredentialManager::new(
        session.clone(),
        RegistrationContext::linked_for_test(actr_protocol::RegisterRequest {
            realm: realm.clone(),
            actr_type: actr_type.clone(),
            ..Default::default()
        }),
        server.url(),
        None,
    );
    let shutdown = CancellationToken::new();
    let woken_revision = Arc::new(AtomicU64::new(0));
    let woken_for_cb = woken_revision.clone();
    let (controller, membership) = MembershipController::new(
        credential_manager.clone(),
        credential_manager.published_credential().await,
        Arc::new(move |rev| {
            woken_for_cb.store(rev, AtomicOrdering::SeqCst);
        }),
        shutdown.clone(),
    );
    let controller_task = spawn_membership_controller(controller);

    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let client = RelayClient::new(
        "ws://unused".into(),
        server.url(),
        None,
        session.clone(),
        gate,
        shutdown.clone(),
        Some(root.path().to_path_buf()),
        Some("tab-987".into()),
        Some(credential_manager),
    );
    client.install_membership(membership);

    let (_, actr) = client
        .certified_identity(&endpoint, &[3; 32])
        .await
        .expect("relay 401 should soft-renew and succeed on retry");
    assert_eq!(actr.claims().actr_id, endpoint);
    assert_eq!(
        woken_revision.load(AtomicOrdering::SeqCst),
        2,
        "relay-triggered renewal must emit credential publication to unpark AuthRejected signaling"
    );

    expired_enrollment_mock.assert_async().await;
    renew_mock.assert_async().await;
    renewed_enrollment_mock.assert_async().await;

    shutdown.cancel();
    controller_task.await.unwrap();
}

/// Issue #987 criterion 3 & 4: when membership is terminally denied
/// (`SessionPhase::RealmUnavailable`), relay enrollment remains blocked without
/// issuing any network requests, and enrollment diagnostics never leak
/// credentials or request/response bodies.
#[tokio::test]
async fn realm_unavailable_blocks_relay_enrollment_and_diagnostics_omit_secrets() {
    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-denied"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("10.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let mut server = mockito::Server::new_async().await;
    let uncalled_enrollment = server
        .mock("POST", "/relay-identity")
        .expect(0)
        .create_async()
        .await;
    let uncalled_discovery = server
        .mock("GET", "/relay/config")
        .expect(0)
        .create_async()
        .await;

    let claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now_secs() + 600,
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local, 1);
    snapshot.credential = actr_protocol::AIdCredential {
        key_id: 1,
        claims: claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ),
    };
    snapshot.renewal_token = bytes::Bytes::from_static(b"secret-renewal-token-32-bytes!!!");
    let session = SessionState::new(snapshot);
    session.set_realm_unavailable().await;

    let shutdown = CancellationToken::new();
    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let signaling_ws = server.url().replacen("http://", "ws://", 1);
    let client = RelayClient::new(
        signaling_ws,
        server.url(),
        None,
        session,
        gate,
        shutdown.clone(),
        Some(root.path().to_path_buf()),
        Some("tab-denied".into()),
        None,
    );

    let err = client
        .certified_identity(&endpoint, b"secret-renewal-token-32-bytes!!!")
        .await
        .err()
        .expect("denied realm must block relay enrollment");
    let diag = err.to_string();
    assert!(!diag.contains("secret-renewal-token"));
    assert!(!diag.contains("0123456789abcdef"));

    let bg = client.start();
    tokio::time::sleep(Duration::from_millis(80)).await;
    shutdown.cancel();
    bg.await.unwrap();

    uncalled_enrollment.assert_async().await;
    uncalled_discovery.assert_async().await;
}

/// Issue #987 criterion 3: a disconnected heartbeat observing an expired
/// credential and a concurrent relay enrollment HTTP 401 must coalesce into a
/// single Issuer `/renew` attempt and back off when the Issuer is unavailable.
#[tokio::test]
async fn concurrent_disconnected_heartbeat_and_relay_401_coalesce_with_backoff() {
    use crate::lifecycle::CredentialState;
    use crate::lifecycle::heartbeat::heartbeat_task;
    use crate::lifecycle::membership::{MembershipController, spawn_membership_controller};
    use crate::transport::NetworkResult;
    use crate::wire::webrtc::{SignalingClient, SignalingEvent, SignalingStats};
    use actr_protocol::{
        Pong, RegisterRequest, RegisterResponse, RouteCandidatesRequest, RouteCandidatesResponse,
        ServiceAvailabilityState, SignalingEnvelope, UnregisterResponse,
    };
    use actr_runtime_mailbox::{Mailbox, MailboxStats, MessagePriority, MessageRecord};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct DisconnectedSignaling;
    #[async_trait::async_trait]
    impl SignalingClient for DisconnectedSignaling {
        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }
        async fn disconnect(&self) -> NetworkResult<()> {
            Ok(())
        }
        async fn send_register_request(
            &self,
            _request: RegisterRequest,
        ) -> NetworkResult<RegisterResponse> {
            unimplemented!()
        }
        async fn send_unregister_request(
            &self,
            _actr_id: ActrId,
            _credential: actr_protocol::AIdCredential,
            _reason: Option<String>,
        ) -> NetworkResult<UnregisterResponse> {
            unimplemented!()
        }
        async fn send_heartbeat(
            &self,
            _actr_id: ActrId,
            _credential: actr_protocol::AIdCredential,
            _availability: ServiceAvailabilityState,
            _power_reserve: f32,
            _mailbox_backlog: f32,
        ) -> NetworkResult<Pong> {
            unimplemented!()
        }
        async fn send_route_candidates_request(
            &self,
            _actr_id: ActrId,
            _credential: actr_protocol::AIdCredential,
            _request: RouteCandidatesRequest,
        ) -> NetworkResult<RouteCandidatesResponse> {
            unimplemented!()
        }
        async fn get_signing_key(
            &self,
            _actr_id: ActrId,
            _credential: actr_protocol::AIdCredential,
            _key_id: u32,
        ) -> NetworkResult<(u32, Vec<u8>)> {
            unimplemented!()
        }
        async fn send_envelope(&self, _envelope: SignalingEnvelope) -> NetworkResult<()> {
            Ok(())
        }
        async fn receive_envelope(&self) -> NetworkResult<Option<SignalingEnvelope>> {
            Ok(None)
        }
        fn is_connected(&self) -> bool {
            false
        }
        fn get_stats(&self) -> SignalingStats {
            SignalingStats::default()
        }
        fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<SignalingEvent> {
            let (_tx, rx) = tokio::sync::broadcast::channel(1);
            rx
        }
        async fn set_actr_id(&self, _actr_id: ActrId) {}
        async fn set_credential_state(&self, _credential_state: CredentialState) {}
        async fn clear_identity(&self) {}
    }

    struct NoopMailbox;
    #[async_trait::async_trait]
    impl Mailbox for NoopMailbox {
        async fn enqueue(
            &self,
            _from: Vec<u8>,
            _from_type: Option<Vec<u8>>,
            _payload: Vec<u8>,
            _priority: MessagePriority,
        ) -> actr_runtime_mailbox::StorageResult<uuid::Uuid> {
            Ok(uuid::Uuid::nil())
        }
        async fn dequeue(&self) -> actr_runtime_mailbox::StorageResult<Vec<MessageRecord>> {
            Ok(Vec::new())
        }
        async fn ack(&self, _message_id: uuid::Uuid) -> actr_runtime_mailbox::StorageResult<()> {
            Ok(())
        }
        async fn status(&self) -> actr_runtime_mailbox::StorageResult<MailboxStats> {
            Ok(MailboxStats {
                queued_messages: 0,
                inflight_messages: 0,
                queued_by_priority: Default::default(),
            })
        }
    }

    let root = tempfile::tempdir().unwrap();
    let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
    let realm = "test@example.com".to_string();
    let signer = crate::issuer_client::actr_signer_for_scoped(
        root.path(),
        &realm,
        &actr_type,
        Some("tab-coalesce"),
    )
    .unwrap();
    let local = ActrId::from_string_repr("11.test@example.com").unwrap();
    let endpoint = local.to_string_repr();
    let now = now_secs();

    // Custom HTTP server: returns 401 on `/relay-identity`, and holds `/renew`
    // briefly before returning 503 so concurrent heartbeat + relay triggers
    // overlap in flight, while counting `/renew` hits across 300ms (6 heartbeat
    // ticks at 40ms) to prove both coalescing and 1s retry backoff.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let renew_hits = Arc::new(AtomicUsize::new(0));
    let renew_hits_srv = renew_hits.clone();
    let srv_shutdown = CancellationToken::new();
    let srv_shutdown_child = srv_shutdown.clone();
    let server_task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = srv_shutdown_child.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut stream, _)) = accepted else {
                break;
            };
            let renew_hits_conn = renew_hits_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                if head.starts_with("POST /relay-identity") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                } else if head.starts_with("POST /renew") {
                    renew_hits_conn.fetch_add(1, AtomicOrdering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            });
        }
    });

    let expired_claims = actr_protocol::IdentityClaims {
        realm: realm.clone(),
        actr_id: endpoint.clone(),
        expires_at: now.saturating_sub(20),
        protocol_version: 1,
        issuer: realm.clone(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type: actr_type.clone(),
        member: "member-1".into(),
        client_key: "fixture-client".into(),
        role: actr_protocol::MemberRole::Owner as i32,
        development: Some(false),
        actr_public_key: Some(signer.public_key().to_vec().into()),
    };
    let expired_cred = actr_protocol::AIdCredential {
        key_id: 1,
        claims: expired_claims.encode_to_vec().into(),
        signature: bytes::Bytes::from_static(&[0; 64]),
    };
    let expired_ts = prost_types::Timestamp {
        seconds: now.saturating_sub(20) as i64,
        nanos: 0,
    };
    let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
    snapshot.credential = expired_cred.clone();
    snapshot.credential_expires_at = expired_ts;
    snapshot.renewal_token = bytes::Bytes::from_static(&[7; 32]);
    snapshot.renewal_token_expires_at = prost_types::Timestamp {
        seconds: (now + 3600) as i64,
        nanos: 0,
    };
    let session = SessionState::new(snapshot);
    let issuer_url = format!("http://{addr}");
    let manager = CredentialManager::new(
        session.clone(),
        RegistrationContext::linked_for_test(RegisterRequest {
            realm: realm.clone(),
            actr_type: actr_type.clone(),
            ..Default::default()
        }),
        issuer_url.clone(),
        None,
    );
    let shutdown = CancellationToken::new();
    let (controller, membership) = MembershipController::new(
        manager.clone(),
        manager.published_credential().await,
        Arc::new(|_| {}),
        shutdown.clone(),
    );
    let controller_task = spawn_membership_controller(controller);

    let gate = Arc::new(WebSocketGate::new_relay(
        Arc::new(RpcCorrelation::new()),
        Arc::new(DataChunkRegistry::new()),
        PeerTypes::default(),
    ));
    let relay = RelayClient::new(
        "ws://unused".into(),
        issuer_url.clone(),
        None,
        session,
        gate,
        shutdown.clone(),
        Some(root.path().to_path_buf()),
        Some("tab-coalesce".into()),
        Some(manager.clone()),
    );
    relay.install_membership(membership.clone());

    // Start fast 40ms disconnected heartbeat ticks concurrently with relay 401.
    let hb_task = tokio::spawn(heartbeat_task(
        shutdown.clone(),
        Arc::new(DisconnectedSignaling),
        local.clone(),
        CredentialState::new(expired_cred, Some(expired_ts), None),
        Arc::new(NoopMailbox),
        Duration::from_millis(40),
        RegisterRequest {
            realm,
            actr_type,
            ..Default::default()
        },
        issuer_url,
        None,
        Some(manager),
        None,
        Some(membership),
    ));

    let relay_res = relay.certified_identity(&endpoint, &[7; 32]).await;
    assert!(relay_res.is_err());

    // Let several 40ms heartbeat ticks elapse inside the 1s disconnected
    // refresh backoff window; neither concurrent overlap nor rapid heartbeat
    // ticks may send a second `/renew`.
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(
        renew_hits.load(AtomicOrdering::SeqCst),
        1,
        "concurrent disconnected heartbeat and relay 401 must coalesce and back off"
    );

    shutdown.cancel();
    srv_shutdown.cancel();
    hb_task.await.unwrap();
    controller_task.await.unwrap();
    server_task.await.unwrap();
}
