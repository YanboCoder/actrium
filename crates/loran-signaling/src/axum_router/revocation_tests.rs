//! Regressions for durable client state changing between authentication and upgrade.

use super::*;
use crate::server::SignalingServerHandle;
use actr_protocol::actr_key_proof::{
    ActrKeyProofOperation, sign_actr_key_proof, verify_actr_key_proof,
};
use actr_protocol::realm_membership::{Role, client_key_id};
use actr_protocol::{
    ActrToSignaling, Ping, RegisterRequest, SignalingEnvelope, actr_to_signaling,
    signaling_envelope, signaling_to_actr,
};
use ed25519_dalek::{Signer as _, SigningKey};
use futures_util::{SinkExt, StreamExt};
use platform::realm::membership;
use tokio::sync::Notify;
use tokio::time::{Duration, timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const REALM: &str = "review305@example.com";

async fn fixture(serial: u64, signing: &SigningKey) -> (ActrId, AIdCredential, membership::Signer) {
    let device = SigningKey::from_bytes(&[serial as u8; 32]);
    let key_id = client_key_id(&device.verifying_key().to_bytes());
    let member = format!("{serial:016x}");
    let pool = platform::storage::db::get_database().get_pool();
    sqlx::query("INSERT INTO realm_member (realm, member_id, role, status, created_at) VALUES (?, ?, 'editor', 'active', unixepoch())")
        .bind(REALM).bind(&member).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO realm_client_key (realm, key_id, public_key, member_id, registered_at) VALUES (?, ?, ?, ?, unixepoch())")
        .bind(REALM).bind(&key_id).bind(device.verifying_key().to_bytes().to_vec()).bind(&member).execute(pool).await.unwrap();
    let actr_type = ActrType {
        publisher: "review".into(),
        name: "client".into(),
        version: "1.0.0".into(),
    };
    let actr = ActrId {
        realm: REALM.into(),
        serial_number: serial,
    };
    sqlx::query("INSERT INTO issued_actr_identity (realm, serial_number, actr_type, member_id, client_key_id, issued_at) VALUES (?, ?, ?, ?, ?, unixepoch())")
        .bind(REALM).bind(serial as i64).bind(actr_type.to_string_repr()).bind(&member).bind(&key_id).execute(pool).await.unwrap();
    let actr_key = SigningKey::from_bytes(&[(serial as u8) ^ 0xa5; 32]);
    let mut registration = RegisterRequest {
        realm: REALM.into(),
        actr_type: actr_type.clone(),
        ..Default::default()
    };
    sign_actr_key_proof(
        &mut registration,
        ActrKeyProofOperation::Register,
        &actr_key,
    );
    verify_actr_key_proof(&registration, ActrKeyProofOperation::Register).unwrap();
    let claims = IdentityClaims {
        realm: REALM.into(),
        actr_id: actr.to_string_repr(),
        expires_at: chrono::Utc::now().timestamp() as u64 + 3600,
        protocol_version: 1,
        issuer: REALM.into(),
        provider: "provider.example".into(),
        audience: "actr.signaling".into(),
        actr_type,
        member: member.clone(),
        client_key: key_id.clone(),
        role: actr_protocol::MemberRole::Editor as i32,
        development: None,
        actr_public_key: registration.actr_public_key.clone(),
    }
    .encode_to_vec();
    let credential = AIdCredential {
        key_id: 305,
        signature: signing.sign(&claims).to_bytes().to_vec().into(),
        claims: claims.into(),
    };
    let signer = membership::Signer {
        realm: REALM.into(),
        key_id,
        member_id: member,
        role: Role::Editor,
    };
    (actr, credential, signer)
}

fn address(base: &str, actr: &ActrId, credential: &AIdCredential, pause: bool) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    // Encode the three characters in standard base64 that have URL semantics.
    let escape = |s: String| {
        s.replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D")
    };
    format!(
        "{base}/ws?actr_id={}&key_id={}&claims={}&signature={}&pause={pause}",
        actr.to_string_repr(),
        credential.key_id,
        escape(b64.encode(&credential.claims)),
        escape(b64.encode(&credential.signature))
    )
}

async fn initialize() -> SigningKey {
    static DIR: tokio::sync::OnceCell<tempfile::TempDir> = tokio::sync::OnceCell::const_new();
    let dir = DIR
        .get_or_init(|| async {
            let dir = tempfile::tempdir().unwrap();
            if let Err(error) = platform::storage::db::set_db_path(dir.path()).await {
                assert!(error.to_string().contains("already initialized"), "{error}");
            }
            dir
        })
        .await;
    if RealmEntity::get(REALM).await.unwrap().is_none() {
        RealmEntity::create(REALM.into()).await.unwrap();
    }
    AIdCredentialValidator::init(dir.path()).await.unwrap();
    let signing = SigningKey::from_bytes(&[77; 32]);
    AIdCredentialValidator::populate_key(
        REALM,
        305,
        &signing.verifying_key(),
        chrono::Utc::now().timestamp() as u64 + 3600,
    )
    .await
    .unwrap();
    signing
}

#[tokio::test]
#[serial_test::serial]
async fn revocation_or_rebinding_during_upgrade_closes_connection() {
    let signing = initialize().await;
    let (control_actr, control_credential, control_signer) = fixture(2, &signing).await;
    let mut server = SignalingServer::new();
    server.provider_id = "provider.example".into();
    let server = Arc::new(server);
    let handle = server.handle();
    let cancel = tokio_util::sync::CancellationToken::new();
    let follower = tokio::spawn(crate::server::follow_realm_retirements(
        handle.clone(),
        cancel.clone(),
    ));
    tokio::task::yield_now().await;
    let ready = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let state = SignalingState {
        server,
        counters: None,
        require_url_auth: true,
        shutdown: cancel.clone(),
    };
    let app = Router::new()
        .route("/ws", get(websocket_handler))
        .with_state(state)
        .layer(axum::middleware::from_fn({
            let ready = ready.clone();
            let release = release.clone();
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let ready = ready.clone();
                let release = release.clone();
                async move {
                    let pause = request
                        .uri()
                        .query()
                        .is_some_and(|q| q.contains("pause=true"));
                    let response = next.run(request).await;
                    if pause {
                        assert_eq!(
                            response.status(),
                            axum::http::StatusCode::SWITCHING_PROTOCOLS
                        );
                        ready.notify_one();
                        release.notified().await;
                    }
                    response
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("ws://{}", listener.local_addr().unwrap());
    let listener_task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    // Control: a normally connected client is closed by the real revocation follower.
    let (mut control, _) = connect_async(address(&base, &control_actr, &control_credential, false))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        while !handle
            .actr_id_index
            .read()
            .await
            .contains_key(&control_actr)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    membership::revoke_client(&control_signer, &control_signer.key_id)
        .await
        .unwrap();
    let closed = timeout(Duration::from_secs(3), control.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(&closed, Message::Close(Some(frame)) if u16::from(frame.code) == 1008));

    for (serial, rebind, replacement_first) in
        [(1, false, false), (3, true, false), (5, true, true)]
    {
        let (actr, credential, signer) = fixture(serial, &signing).await;
        // A cached row makes completion of the real revocation subscriber observable.
        let actr_type = IdentityClaims::decode(credential.claims.as_ref())
            .unwrap()
            .actr_type;
        handle
            .actr_registry
            .write()
            .await
            .register_service(actr.clone(), actr_type, "upgrade-race".into(), vec![], None)
            .unwrap();
        let url = address(&base, &actr, &credential, true);
        let connecting = tokio::spawn(async move { connect_async(url).await });
        timeout(Duration::from_secs(3), ready.notified())
            .await
            .unwrap();
        assert!(!handle.actr_id_index.read().await.contains_key(&actr));
        let replacement = if rebind {
            // Persist the same Actr-to-key transition as a credential reissue.
            let device = SigningKey::from_bytes(&[44 + serial as u8; 32]);
            let key_id = client_key_id(&device.verifying_key().to_bytes());
            let pool = platform::storage::db::get_database().get_pool();
            sqlx::query("INSERT INTO realm_client_key (realm, key_id, public_key, member_id, registered_at) VALUES (?, ?, ?, ?, unixepoch())")
                .bind(REALM).bind(&key_id).bind(device.verifying_key().to_bytes().to_vec())
                .bind(&signer.member_id).execute(pool).await.unwrap();
            sqlx::query("UPDATE issued_actr_identity SET client_key_id = ? WHERE realm = ? AND serial_number = ?")
                .bind(&key_id).bind(REALM).bind(serial as i64).execute(pool).await.unwrap();
            let mut claims = IdentityClaims::decode(credential.claims.as_ref()).unwrap();
            claims.client_key = key_id;
            let claims = claims.encode_to_vec();
            Some(AIdCredential {
                key_id: credential.key_id,
                signature: signing.sign(&claims).to_bytes().to_vec().into(),
                claims: claims.into(),
            })
        } else {
            membership::revoke_client(&signer, &signer.key_id)
                .await
                .unwrap();
            timeout(Duration::from_secs(3), async {
                while handle
                    .actr_registry
                    .read()
                    .await
                    .get_actr_type(&actr)
                    .is_some()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            None
        };
        assert!(
            membership::credential_refused(&actr, &signer.key_id)
                .await
                .unwrap()
        );
        let ping = |credential: AIdCredential| {
            SignalingEnvelope {
                envelope_version: actr_protocol::SIGNALING_ENVELOPE_VERSION,
                envelope_id: "upgrade-race-ping".into(),
                reply_for: None,
                traceparent: None,
                tracestate: None,
                flow: Some(signaling_envelope::Flow::ActrToServer(ActrToSignaling {
                    source: actr.clone(),
                    credential,
                    payload: Some(actr_to_signaling::Payload::Ping(Ping::default())),
                })),
            }
            .encode_to_vec()
        };
        let mut incumbent = if replacement_first {
            let replacement = replacement.as_ref().unwrap();
            let (mut ws, _) = connect_async(address(&base, &actr, replacement, false))
                .await
                .unwrap();
            ws.send(Message::Binary(ping(replacement.clone()).into()))
                .await
                .unwrap();
            let message = timeout(Duration::from_secs(3), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let Message::Binary(bytes) = message else {
                panic!("expected healthy incumbent: {message:?}");
            };
            let response = SignalingEnvelope::decode(bytes.as_ref()).unwrap();
            assert!(matches!(
                response.flow,
                Some(signaling_envelope::Flow::ServerToActr(
                    actr_protocol::SignalingToActr {
                        payload: Some(signaling_to_actr::Payload::Pong(_)),
                        ..
                    }
                ))
            ));
            Some(ws)
        } else {
            None
        };
        let incumbent_id = handle.actr_id_index.read().await.get(&actr).cloned();
        let registry_type_before = handle
            .actr_registry
            .read()
            .await
            .get_actr_type(&actr)
            .cloned();
        release.notify_one();
        let (mut ws, _) = timeout(Duration::from_secs(3), connecting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // Sending immediately must never yield an authenticated Pong.
        let _ = ws
            .send(Message::Binary(ping(credential.clone()).into()))
            .await;
        let message = timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(&message, Message::Close(Some(frame)) if u16::from(frame.code) == 1008),
            "{message:?}"
        );
        if replacement_first {
            assert_eq!(
                handle.actr_id_index.read().await.get(&actr).cloned(),
                incumbent_id,
                "rejecting an obsolete handshake must preserve the incumbent's routing index"
            );
            assert!(
                handle
                    .clients
                    .read()
                    .await
                    .contains_key(incumbent_id.as_ref().unwrap())
            );
            assert!(
                handle
                    .actr_registry
                    .read()
                    .await
                    .get_actr_type(&actr)
                    .is_some()
            );
        } else {
            assert!(!handle.actr_id_index.read().await.contains_key(&actr));
            assert!(
                !handle
                    .clients
                    .read()
                    .await
                    .values()
                    .any(|client| client.actr_id.as_ref() == Some(&actr))
            );
        }
        // A rejected candidate must not publish a row or remove the current
        // binding's existing discovery metadata (including a cached row).
        assert_eq!(
            handle
                .actr_registry
                .read()
                .await
                .get_actr_type(&actr)
                .cloned(),
            registry_type_before
        );
        let fresh = connect_async(address(&base, &actr, &credential, false))
            .await
            .unwrap_err();
        assert!(
            matches!(&fresh, tokio_tungstenite::tungstenite::Error::Http(response)
            if response.status() == axum::http::StatusCode::FORBIDDEN)
        );
        if let Some(replacement) = replacement {
            // Only the obsolete credential is refused; the new binding works.
            let mut ws = if let Some(ws) = incumbent.take() {
                ws
            } else {
                connect_async(address(&base, &actr, &replacement, false))
                    .await
                    .unwrap()
                    .0
            };
            ws.send(Message::Binary(ping(replacement).into()))
                .await
                .unwrap();
            let message = timeout(Duration::from_secs(3), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let Message::Binary(bytes) = message else {
                panic!("{message:?}");
            };
            let response = SignalingEnvelope::decode(bytes.as_ref()).unwrap();
            assert!(matches!(
                response.flow,
                Some(signaling_envelope::Flow::ServerToActr(
                    actr_protocol::SignalingToActr {
                        payload: Some(signaling_to_actr::Payload::Pong(_)),
                        ..
                    }
                ))
            ));
            ws.close(None).await.unwrap();
        }
    }
    cancel.cancel();
    listener_task.abort();
    follower.abort();
}

async fn live_server() -> (String, SignalingServerHandle, tokio::task::JoinHandle<()>) {
    live_server_with_shutdown(tokio_util::sync::CancellationToken::new()).await
}

async fn live_server_with_shutdown(
    shutdown: tokio_util::sync::CancellationToken,
) -> (String, SignalingServerHandle, tokio::task::JoinHandle<()>) {
    let mut server = SignalingServer::new();
    server.provider_id = "provider.example".into();
    let handle = server.handle();
    let app = Router::new()
        .route("/ws", get(websocket_handler))
        .with_state(SignalingState {
            server: Arc::new(server),
            counters: None,
            require_url_auth: true,
            shutdown,
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("ws://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (base, handle, task)
}

#[tokio::test]
#[serial_test::serial]
async fn removed_connection_during_registration_receives_policy_close() {
    let signing = initialize().await;
    let (actr, credential, signer) = fixture(93, &signing).await;
    let (base, handle, listener) = live_server().await;

    // Hold setup at index insertion while it owns the clients write lock.
    let index = handle.actr_id_index.write().await;
    let (mut ws, _) = connect_async(address(&base, &actr, &credential, false))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        while handle.clients.try_read().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Tokio's fair lock puts this cleanup before setup's registration read.
    // The real revocation follower can remove this row during the intervening
    // pending-registration query. Force that order without a timing sleep.
    let cleanup = handle.clients.write();
    tokio::pin!(cleanup);
    assert!(futures_util::poll!(cleanup.as_mut()).is_pending());
    drop(index);
    let mut clients = timeout(Duration::from_secs(3), cleanup).await.unwrap();
    membership::revoke_client(&signer, &signer.key_id)
        .await
        .unwrap();
    let client_id = handle.actr_id_index.write().await.remove(&actr).unwrap();
    assert!(clients.remove(&client_id).is_some());
    drop(clients);

    let frame = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(frame, Message::Close(Some(frame)) if u16::from(frame.code) == 1008),
        "a removed setup connection must send a policy Close before dropping the socket"
    );
    listener.abort();
}

#[tokio::test]
#[serial_test::serial]
async fn router_reload_closes_old_signaling_connections() {
    let signing = initialize().await;
    let (actr, credential, _) = fixture(91, &signing).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let (old_base, old, old_task) = live_server_with_shutdown(shutdown.clone()).await;
    let (mut ws, _) = connect_async(address(&old_base, &actr, &credential, false))
        .await
        .unwrap();
    shutdown.cancel();
    let frame = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        frame,
        Message::Close(Some(frame))
            if frame.code == tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Restart
    ));
    let (new_base, new, new_task) = live_server().await;
    let (mut replacement, _) = connect_async(address(&new_base, &actr, &credential, false))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if !old.actr_id_index.read().await.contains_key(&actr)
                && new.actr_id_index.read().await.contains_key(&actr)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    replacement.close(None).await.unwrap();
    old_task.abort();
    new_task.abort();
}

async fn rebind(
    actr: &ActrId,
    credential: &AIdCredential,
    member: &membership::Signer,
    signing: &SigningKey,
) -> AIdCredential {
    let device = SigningKey::from_bytes(&[120 + actr.serial_number as u8; 32]);
    let key_id = client_key_id(&device.verifying_key().to_bytes());
    let pool = platform::storage::db::get_database().get_pool();
    sqlx::query("INSERT INTO realm_client_key (realm, key_id, public_key, member_id, registered_at) VALUES (?, ?, ?, ?, unixepoch())")
        .bind(&actr.realm).bind(&key_id).bind(device.verifying_key().to_bytes().to_vec())
        .bind(&member.member_id).execute(pool).await.unwrap();
    sqlx::query(
        "UPDATE issued_actr_identity SET client_key_id = ? WHERE realm = ? AND serial_number = ?",
    )
    .bind(&key_id)
    .bind(&actr.realm)
    .bind(actr.serial_number as i64)
    .execute(pool)
    .await
    .unwrap();
    let mut claims = IdentityClaims::decode(credential.claims.as_ref()).unwrap();
    claims.client_key = key_id;
    let claims = claims.encode_to_vec();
    AIdCredential {
        key_id: credential.key_id,
        signature: signing.sign(&claims).to_bytes().to_vec().into(),
        claims: claims.into(),
    }
}

fn ping_frame(actr: &ActrId, credential: &AIdCredential) -> Vec<u8> {
    SignalingEnvelope {
        envelope_version: actr_protocol::SIGNALING_ENVELOPE_VERSION,
        envelope_id: "live-reissue-ping".into(),
        flow: Some(signaling_envelope::Flow::ActrToServer(ActrToSignaling {
            source: actr.clone(),
            credential: credential.clone(),
            payload: Some(actr_to_signaling::Payload::Ping(Ping::default())),
        })),
        ..Default::default()
    }
    .encode_to_vec()
}

type TestSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn expect_pong(ws: &mut TestSocket, actr: &ActrId, credential: &AIdCredential) {
    ws.send(Message::Binary(ping_frame(actr, credential).into()))
        .await
        .unwrap();
    let message = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Binary(bytes) = message else {
        panic!("expected Pong, got {message:?}");
    };
    let envelope = SignalingEnvelope::decode(bytes.as_ref()).unwrap();
    assert!(matches!(
        envelope.flow,
        Some(signaling_envelope::Flow::ServerToActr(
            actr_protocol::SignalingToActr {
                payload: Some(signaling_to_actr::Payload::Pong(_)),
                ..
            }
        ))
    ));
}

#[tokio::test]
#[serial_test::serial]
async fn live_reissue_closes_old_connection_and_preserves_replacement() {
    let signing = initialize().await;
    let (base, handle, listener) = live_server().await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let follower = tokio::spawn(crate::server::follow_realm_retirements(
        handle.clone(),
        cancel.clone(),
    ));
    let (actr, old, member) = fixture(11, &signing).await;
    let (mut ws, _) = connect_async(address(&base, &actr, &old, false))
        .await
        .unwrap();
    expect_pong(&mut ws, &actr, &old).await;
    let new = rebind(&actr, &old, &member, &signing).await;
    platform::realm::changes::announce_actr(&actr);
    let closed = timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("reissued connection stayed authorized")
        .unwrap()
        .unwrap();
    assert!(matches!(closed, Message::Close(Some(frame)) if u16::from(frame.code) == 1008));
    membership::revoke_client(&member, &member.key_id)
        .await
        .unwrap();
    let (mut replacement, _) = connect_async(address(&base, &actr, &new, false))
        .await
        .unwrap();
    expect_pong(&mut replacement, &actr, &new).await;
    // A delayed actr-change notification must preserve the new binding's state.
    platform::realm::changes::announce_actr(&actr);
    expect_pong(&mut replacement, &actr, &new).await;
    let actr_type = IdentityClaims::decode(new.claims.as_ref())
        .unwrap()
        .actr_type;
    handle.presence_manager.write().await.subscribe(
        actr.clone(),
        actr_type.clone(),
        actr_type.clone(),
    );
    // Also exercise cleanup of an obsolete connection alongside an installed
    // replacement, as can happen to a change subscriber's earlier snapshot.
    let (egress, _data_rx, mut control_rx) = crate::server::ClientEgress::new(
        Default::default(),
        Arc::new(crate::server::SignalingQueueMetrics::default()),
    );
    handle.clients.write().await.insert(
        "obsolete-key-snapshot".into(),
        crate::server::ClientConnection {
            id: "obsolete-key-snapshot".into(),
            actr_id: Some(actr.clone()),
            credential: Some(old),
            egress,
            client_ip: None,
            webrtc_role: None,
        },
    );
    crate::server::disable_actr(&handle, &actr).await;
    assert!(matches!(
        control_rx.try_recv(),
        Ok(axum::extract::ws::Message::Close(_))
    ));
    expect_pong(&mut replacement, &actr, &new).await;
    assert_eq!(
        handle
            .presence_manager
            .read()
            .await
            .get_subscribers(&actr.realm, &actr_type),
        vec![&actr]
    );
    assert!(
        handle
            .actr_registry
            .read()
            .await
            .get_actr_type(&actr)
            .is_some()
    );
    assert!(handle.actr_id_index.read().await.contains_key(&actr));
    replacement.close(None).await.unwrap();
    cancel.cancel();
    listener.abort();
    follower.abort();
}

#[tokio::test]
#[serial_test::serial]
async fn live_reissue_refuses_messages_before_actr_change_is_processed() {
    let signing = initialize().await;
    // Deliberately omit the change follower: message authorization must stand alone.
    let (base, _handle, listener) = live_server().await;
    for (serial, kind) in [(12, "ping"), (13, "discovery"), (14, "relay")] {
        let (actr, old, member) = fixture(serial, &signing).await;
        let (mut ws, _) = connect_async(address(&base, &actr, &old, false))
            .await
            .unwrap();
        expect_pong(&mut ws, &actr, &old).await;
        let new = rebind(&actr, &old, &member, &signing).await;
        membership::revoke_client(&member, &member.key_id)
            .await
            .unwrap();
        let mut envelope = SignalingEnvelope::decode(ping_frame(&actr, &old).as_slice()).unwrap();
        if kind == "discovery" {
            let Some(signaling_envelope::Flow::ActrToServer(request)) = &mut envelope.flow else {
                unreachable!()
            };
            request.payload = Some(actr_to_signaling::Payload::DiscoveryRequest(
                Default::default(),
            ));
        } else if kind == "relay" {
            envelope.flow = Some(signaling_envelope::Flow::ActrRelay(
                actr_protocol::ActrRelay {
                    source: actr.clone(),
                    target: actr.clone(),
                    credential: old.clone(),
                    ..Default::default()
                },
            ));
        }
        ws.send(Message::Binary(envelope.encode_to_vec().into()))
            .await
            .unwrap();
        let closed = timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(&closed, Message::Close(Some(frame)) if u16::from(frame.code) == 1008),
            "{kind} used obsolete authorization: {closed:?}"
        );
        let (mut replacement, _) = connect_async(address(&base, &actr, &new, false))
            .await
            .unwrap();
        expect_pong(&mut replacement, &actr, &new).await;
        // A valid connection must not accept a message carrying the old key's credential either.
        replacement
            .send(Message::Binary(envelope.encode_to_vec().into()))
            .await
            .unwrap();
        let rejected = timeout(Duration::from_secs(3), replacement.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Binary(bytes) = rejected else {
            panic!("{rejected:?}");
        };
        let rejected = SignalingEnvelope::decode(bytes.as_ref()).unwrap();
        assert!(matches!(
            rejected.flow,
            Some(signaling_envelope::Flow::ServerToActr(
                actr_protocol::SignalingToActr {
                    payload: Some(signaling_to_actr::Payload::Error(
                        actr_protocol::ErrorResponse { code: 401, .. }
                    )),
                    ..
                }
            ))
        ));
        expect_pong(&mut replacement, &actr, &new).await;
        replacement.close(None).await.unwrap();
    }
    listener.abort();
}
