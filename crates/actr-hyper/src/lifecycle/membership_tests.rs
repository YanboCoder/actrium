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
async fn externally_reissued_credential_reaches_the_membership_watch() {
    let actr_id = actr(1);
    let state = session(&actr_id, 1, true);
    let shutdown = CancellationToken::new();
    let (controller, handle) = controller(
        &actr_id,
        state.clone(),
        "http://127.0.0.1:1".into(),
        Arc::new(|_| {}),
        shutdown.clone(),
    );
    let mut published = handle.credential_rx();
    let task = spawn_membership_controller(controller);
    let mut replacement = state.snapshot().await;
    replacement.generation = 2;
    replacement.credential = credential_for_actr(&actr_id, 9, 4_000_000_000);
    state.commit_hard_rebind(replacement).await;
    tokio::time::timeout(Duration::from_secs(1), published.changed())
        .await
        .expect("reissued credential was not published")
        .unwrap();
    assert_eq!(published.borrow().credential.key_id, 9);
    assert_eq!(published.borrow().revision, 2);
    shutdown.cancel();
    task.await.unwrap();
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

#[tokio::test]
async fn proactive_rate_limit_does_not_hold_controller_or_block_realm_denied() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let renew = server
        .mock("POST", "/renew")
        .with_status(429)
        .with_header("retry-after", "3600")
        .expect(1)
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

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle.resolve_proactive())
        .await
        .expect("429 Retry-After must not sleep inside MembershipController");
    assert_eq!(
        outcome,
        MembershipResolution::DeferredAfter(Duration::from_secs(120))
    );
    renew.assert_async().await;

    let denied = tokio::time::timeout(
        Duration::from_secs(2),
        handle.resolve(AuthVerdict::RealmDenied, 1),
    )
    .await
    .expect("RealmDenied must proceed immediately after 429");
    assert_eq!(denied, MembershipResolution::Denied);

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn concurrent_same_revision_reports_coalesce_during_transient_issuer_outage() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let actr_id = actr(1);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hit_count = Arc::new(AtomicU64::new(0));
    let hit_count_server = hit_count.clone();
    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        hit_count_server.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).await;
        // Hold the single-flight HTTP request briefly so all concurrent
        // reporters enqueue before the 503 response arrives.
        tokio::time::sleep(Duration::from_millis(60)).await;
        stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    });

    let shutdown = CancellationToken::new();
    let (controller, handle) = controller(
        &actr_id,
        session(&actr_id, 1, true),
        format!("http://{addr}"),
        Arc::new(|_| {}),
        shutdown.clone(),
    );
    let task = spawn_membership_controller(controller);

    let tasks: Vec<_> = (0..6)
        .map(|_| {
            let handle = handle.clone();
            tokio::spawn(async move { handle.resolve(AuthVerdict::Rejected, 1).await })
        })
        .collect();

    for t in tasks {
        assert_eq!(t.await.unwrap(), MembershipResolution::Deferred);
    }
    assert_eq!(
        hit_count.load(Ordering::SeqCst),
        1,
        "concurrent heartbeat/relay/signaling rejections during an Issuer outage must coalesce into one HTTP request"
    );

    server_task.await.unwrap();
    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn rejected_rate_limit_preserves_retry_after_duration() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let renew = server
        .mock("POST", "/renew")
        .with_status(429)
        .with_header("retry-after", "30")
        .expect(1)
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

    let outcome = handle.resolve(AuthVerdict::Rejected, 1).await;
    assert_eq!(
        outcome,
        MembershipResolution::DeferredAfter(Duration::from_secs(30)),
        "on-demand Rejected path must preserve Issuer Retry-After"
    );
    renew.assert_async().await;

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn coalescing_does_not_swallow_rejection_of_freshly_published_revision() {
    let actr_id = actr(1);
    let mut server = mockito::Server::new_async().await;
    let response_rev2 = RegisterResponse {
        result: Some(register_response::Result::Success(register_ok(&actr_id, 9))),
    };
    let first_reissue = server
        .mock("POST", "/reissue")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(response_rev2.encode_to_vec())
        .expect(1)
        .create_async()
        .await;

    let handle_slot = Arc::new(std::sync::Mutex::new(None::<MembershipHandle>));
    let follow_up_rx = Arc::new(std::sync::Mutex::new(
        None::<tokio::sync::oneshot::Receiver<MembershipResolution>>,
    ));
    let handle_for_wake = handle_slot.clone();
    let follow_up_for_wake = follow_up_rx.clone();
    let wake: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |revision| {
        // Deterministically enqueue a rejection for the newly published
        // revision 2 before `MembershipController::run` drains `report_rx`.
        if revision == 2
            && let Some(handle) = handle_for_wake.lock().unwrap().as_ref()
        {
            let (report, rx) = MembershipReport::tracked(AuthVerdict::Rejected, 2);
            handle.report_tx.try_send(report).unwrap();
            *follow_up_for_wake.lock().unwrap() = Some(rx);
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
    *handle_slot.lock().unwrap() = Some(handle.clone());

    // After the first `/reissue` commits `register_ok(&actr_id, 9)` (which
    // installs a usable renewal token), the second recovery round (`2 -> 3`)
    // soft-renews via `POST /renew`.
    let mut renewed_ok = register_ok(&actr_id, 10);
    renewed_ok.credential = credential_for_actr(&actr_id, 10, 4_000_000_100);
    renewed_ok.credential_expires_at = Some(prost_types::Timestamp {
        seconds: 4_000_000_100,
        nanos: 0,
    });
    renewed_ok.renewal_token = Some(Bytes::from(vec![10; 32]));
    renewed_ok.renewal_token_expires_at = Some(prost_types::Timestamp {
        seconds: 5_000_000_100,
        nanos: 0,
    });
    let response_rev3 = RenewCredentialResponse {
        result: Some(renew_credential_response::Result::Success(renewed_ok)),
    };
    let second_renew = server
        .mock("POST", "/renew")
        .with_status(200)
        .with_header("content-type", "application/x-protobuf")
        .with_body(response_rev3.encode_to_vec())
        .expect(1)
        .create_async()
        .await;

    let task = spawn_membership_controller(controller);

    assert_eq!(
        handle.resolve(AuthVerdict::Rejected, 1).await,
        MembershipResolution::Published
    );
    let rx = follow_up_rx
        .lock()
        .unwrap()
        .take()
        .expect("wake callback should have queued rejection for revision 2");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("revision 2 rejection must be processed")
            .unwrap(),
        MembershipResolution::Published
    );
    assert_eq!(
        handle.current_revision(),
        3,
        "rejection targeting freshly published revision 2 must trigger a second re-acquire to revision 3"
    );

    first_reissue.assert_async().await;
    second_renew.assert_async().await;
    shutdown.cancel();
    task.await.unwrap();
}
