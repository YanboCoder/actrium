use super::*;
use crate::lifecycle::credential_manager::{CredentialManager, RegistrationContext};
use crate::lifecycle::session_state::{SessionSnapshot, SessionState};
use actr_protocol::prost::Message as _;
use actr_protocol::{
    AIdCredential, ActrId, ActrType, IdentityClaims, RegisterRequest, RegisterResponse,
    RenewCredentialResponse, TurnCredential, register_response, renew_credential_response,
};
use prost::bytes::Bytes;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

fn actr(serial: u64) -> ActrId {
    ActrId {
        realm: "test7@example.com".to_string(),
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

fn credential_for_actr(actr_id: &ActrId, key_id: u32, expires_at: u64) -> AIdCredential {
    AIdCredential {
        key_id,
        claims: IdentityClaims {
            realm: actr_id.realm.clone(),
            actr_id: actr_id.to_string_repr(),
            expires_at,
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
        }
        .encode_to_vec()
        .into(),
        signature: Bytes::from(vec![0; 64]),
    }
}

fn register_ok(actr_id: &ActrId, key_id: u32) -> register_response::RegisterOk {
    register_response::RegisterOk {
        actr_id: actr_id.clone(),
        credential: credential_for_actr(actr_id, key_id, 4_000_000_000),
        turn_credential: TurnCredential {
            protocol_version: 1,
            realm: "test@example.com".to_string(),
            provider: "provider.example".to_string(),
            audience: "actr.turn".to_string(),
            username: "4000000000:actr".to_string(),
            password: "turn-password".to_string(),
            expires_at: 4_000_000_000,
        },
        credential_expires_at: Some(prost_types::Timestamp {
            seconds: 4_000_000_000,
            nanos: 0,
        }),
        signaling_heartbeat_interval_secs: 30,
        signing_pubkey: Bytes::from(vec![1; 32]),
        signing_key_id: key_id,
        renewal_token: Some(Bytes::from(vec![8; 32])),
        renewal_token_expires_at: Some(prost_types::Timestamp {
            seconds: 5_000_000_000,
            nanos: 0,
        }),
    }
}

fn session(actr_id: &ActrId, revision: u64, token_usable: bool) -> SessionState {
    SessionState::new(SessionSnapshot {
        actr_id: actr_id.clone(),
        credential: credential_for_actr(actr_id, 1, 4_000_000_000),
        credential_expires_at: prost_types::Timestamp {
            seconds: 4_000_000_000,
            nanos: 0,
        },
        turn_credential: TurnCredential {
            protocol_version: 1,
            realm: "test@example.com".to_string(),
            provider: "provider.example".to_string(),
            audience: "actr.turn".to_string(),
            username: "old".to_string(),
            password: "old".to_string(),
            expires_at: 4_000_000_000,
        },
        renewal_token: if token_usable {
            Bytes::from(vec![7; 32])
        } else {
            Bytes::new()
        },
        renewal_token_expires_at: prost_types::Timestamp {
            seconds: if token_usable { 5_000_000_000 } else { 1 },
            nanos: 0,
        },
        generation: revision,
    })
}

fn linked_ctx(actr_id: &ActrId) -> RegistrationContext {
    RegistrationContext::linked_for_test(RegisterRequest {
        actr_type: test_actr_type(),
        realm: actr_id.realm.clone(),
        ..Default::default()
    })
}

fn seed(actr_id: &ActrId, revision: u64) -> PublishedCredential {
    PublishedCredential {
        credential: credential_for_actr(actr_id, 1, 4_000_000_000),
        credential_expires_at: None,
        turn_credential: None,
        actr_id: actr_id.clone(),
        revision,
    }
}

fn controller(
    actr_id: &ActrId,
    session: SessionState,
    endpoint: String,
    wake: Arc<dyn Fn(u64) + Send + Sync>,
    shutdown: CancellationToken,
) -> (MembershipController, MembershipHandle) {
    let revision = session.generation_sync().unwrap();
    MembershipController::new(
        CredentialManager::new(session, linked_ctx(actr_id), endpoint, None),
        seed(actr_id, revision),
        wake,
        shutdown,
    )
}

#[tokio::test]
async fn soft_renew_advances_publication_revision_without_bumping_session_generation() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let response = RenewCredentialResponse {
        result: Some(renew_credential_response::Result::Success(register_ok(
            &actr_id, 9,
        ))),
    };
    let mock = server
        .mock("POST", "/renew")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(response.encode_to_vec())
        .expect(1)
        .create_async()
        .await;

    let session = session(&actr_id, 1, true);
    let shutdown = CancellationToken::new();
    let (controller, handle) = controller(
        &actr_id,
        session.clone(),
        server.url(),
        Arc::new(|_| {}),
        shutdown.clone(),
    );
    let task = spawn_membership_controller(controller);

    assert_eq!(
        handle.resolve(AuthVerdict::Rejected, 1).await,
        MembershipResolution::Published
    );
    assert_eq!(handle.current_revision(), 2);
    assert_eq!(session.generation().await, 1);
    assert_eq!(handle.credential_rx().borrow().credential.key_id, 9);

    shutdown.cancel();
    task.await.unwrap();
    mock.assert_async().await;
}

#[tokio::test]
async fn concurrent_same_revision_reports_do_one_reissue() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let response = RegisterResponse {
        result: Some(register_response::Result::Success(register_ok(&actr_id, 9))),
    };
    let mock = server
        .mock("POST", "/reissue")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(response.encode_to_vec())
        .expect(1)
        .create_async()
        .await;

    let shutdown = CancellationToken::new();
    let (controller, handle) = controller(
        &actr_id,
        session(&actr_id, 1, false),
        server.url(),
        Arc::new(|_| {}),
        shutdown.clone(),
    );
    let task = spawn_membership_controller(controller);

    let requests = (0..8).map(|_| {
        let handle = handle.clone();
        tokio::spawn(async move { handle.resolve(AuthVerdict::Rejected, 1).await })
    });
    let mut published = 0;
    for request in requests {
        match request.await.unwrap() {
            MembershipResolution::Published => published += 1,
            MembershipResolution::Superseded => {}
            other => panic!("unexpected resolution: {other:?}"),
        }
    }

    assert_eq!(published, 1);
    assert_eq!(handle.current_revision(), 2);
    shutdown.cancel();
    task.await.unwrap();
    mock.assert_async().await;
}

#[tokio::test]
async fn transient_failures_resolve_and_later_external_trigger_recovers() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let unavailable = server
        .mock("POST", "/reissue")
        .with_status(503)
        .expect(2)
        .create_async()
        .await;

    let shutdown = CancellationToken::new();
    let (controller, handle) = controller(
        &actr_id,
        session(&actr_id, 1, false),
        server.url(),
        Arc::new(|_| {}),
        shutdown.clone(),
    );
    let task = spawn_membership_controller(controller);

    assert_eq!(
        handle.resolve(AuthVerdict::Rejected, 1).await,
        MembershipResolution::Deferred
    );
    assert_eq!(handle.current_revision(), 1);
    assert_eq!(
        handle.resolve(AuthVerdict::Rejected, 1).await,
        MembershipResolution::Deferred
    );
    assert_eq!(handle.current_revision(), 1);
    unavailable.assert_async().await;
    unavailable.remove_async().await;

    let response = RegisterResponse {
        result: Some(register_response::Result::Success(register_ok(&actr_id, 9))),
    };
    let recovered = server
        .mock("POST", "/reissue")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(response.encode_to_vec())
        .expect(1)
        .create_async()
        .await;
    assert_eq!(
        handle.resolve(AuthVerdict::Rejected, 1).await,
        MembershipResolution::Published
    );
    assert_eq!(handle.current_revision(), 2);

    shutdown.cancel();
    task.await.unwrap();
    recovered.assert_async().await;
}

#[tokio::test]
async fn controller_has_no_background_refresh_or_denied_reprobe() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let renew = server.mock("POST", "/renew").expect(0).create_async().await;
    let reissue = server
        .mock("POST", "/reissue")
        .expect(0)
        .create_async()
        .await;
    let shutdown = CancellationToken::new();
    let (controller, handle) = controller(
        &actr_id,
        session(&actr_id, 1, true),
        server.url(),
        Arc::new(|_| {}),
        shutdown.clone(),
    );
    let task = spawn_membership_controller(controller);

    assert_eq!(
        handle.resolve(AuthVerdict::RealmDenied, 1).await,
        MembershipResolution::Denied
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    shutdown.cancel();
    task.await.unwrap();
    renew.assert_async().await;
    reissue.assert_async().await;
}

#[tokio::test]
async fn publish_is_visible_before_socket_wake() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let response = RegisterResponse {
        result: Some(register_response::Result::Success(register_ok(&actr_id, 9))),
    };
    let _mock = server
        .mock("POST", "/reissue")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(response.encode_to_vec())
        .expect(1)
        .create_async()
        .await;

    let observed = Arc::new(AtomicU64::new(0));
    let receiver_slot = Arc::new(std::sync::Mutex::new(
        None::<watch::Receiver<Arc<PublishedCredential>>>,
    ));
    let observed_for_wake = observed.clone();
    let receiver_for_wake = receiver_slot.clone();
    let wake: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |revision| {
        if let Some(receiver) = receiver_for_wake.lock().unwrap().as_ref() {
            assert_eq!(receiver.borrow().revision, revision);
            observed_for_wake.store(revision, Ordering::SeqCst);
        }
    });

    let shutdown = CancellationToken::new();
    let (controller, handle) = controller(
        &actr_id,
        session(&actr_id, 1, false),
        server.url(),
        wake,
        shutdown.clone(),
    );
    *receiver_slot.lock().unwrap() = Some(handle.credential_rx());
    let task = spawn_membership_controller(controller);

    assert_eq!(
        handle.resolve(AuthVerdict::Rejected, 1).await,
        MembershipResolution::Published
    );
    assert_eq!(observed.load(Ordering::SeqCst), 2);

    shutdown.cancel();
    task.await.unwrap();
}
