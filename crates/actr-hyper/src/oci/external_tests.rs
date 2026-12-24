use super::*;
use actr_framework::test_support::DummyContext;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::{io::AsyncReadExt, sync::oneshot};

fn fixture() -> (ActrId, ActrId, Claims, RpcEnvelope, Arc<SessionGate>) {
    let service = ActrId::from_string_repr("2.service@example.test").unwrap();
    let peer = ActrId::from_string_repr("3.service@example.test").unwrap();
    let instance = Uuid::from_u128(1);
    let now = now_ms();
    let claims = Claims {
        instance: instance.to_string(),
        admission: vec![2; 16],
        launch_digest: vec![3; 32],
        lease_generation: 4,
        request_digest: vec![5; 32],
        deployment_digest: vec![6; 32],
        guest_digest: vec![7; 32],
        profile_digest: vec![8; 32],
        authority_digest: vec![9; 32],
        issued_at_ms: now - 1,
        not_after_ms: now + 4_000,
        measured: true,
        ..Default::default()
    };
    let env = RpcEnvelope {
        direction: Some(Direction::Request as i32),
        timeout_ms: 1000,
        route_key: "example.Service.Call".into(),
        request_id: "one".into(),
        payload: Some(vec![1, 2, 3].into()),
        ..Default::default()
    };
    let gate = Arc::new(SessionGate::default());
    gate.admit(instance, [3; 32], [2; 16], None, now + 30_000, 4)
        .unwrap();
    gate.set_report_deadline(now + 25_000).unwrap();
    (service, peer, claims, env, gate)
}

async fn acknowledge_start(server: &mut UnixStream, service: &ActrId) {
    let mut frame = oci::read_frame(server).await.unwrap();
    let Some(Body::Hello(hello)) = frame.body.take() else {
        panic!("expected Hello")
    };
    assert_eq!(hello.actr.as_ref(), Some(service));
    let session = frame.session.clone();
    assert_eq!(session.len(), oci::SESSION_BYTES);
    assert_eq!(frame.sequence, 0);
    frame.body = Some(Body::HelloAck(oci::HelloAck {
        major: hello.major,
        minor: hello.minor,
        capabilities: hello.capabilities,
    }));
    oci::write_frame(server, &frame).await.unwrap();
    for (sequence, kind) in [(1, InvocationKind::Start), (2, InvocationKind::Ready)] {
        let mut frame = oci::read_frame(server).await.unwrap();
        assert_eq!(frame.session, session);
        assert_eq!(frame.sequence, sequence);
        let Some(Body::Invoke(call)) = frame.body.take() else {
            panic!("expected invocation")
        };
        assert_eq!(call.kind, kind as i32);
        assert_eq!(call.caller.as_ref(), Some(service));
        assert_eq!(call.token.len(), oci::SESSION_BYTES);
        assert!(call.envelope.is_none());
        frame.body = Some(Body::InvokeResult(oci::OperationResult::from(Ok(vec![]))));
        oci::write_frame(server, &frame).await.unwrap();
    }
}

#[tokio::test]
async fn accepts_standard_guest_bytes_only_after_verified_dispatch() {
    let (service, peer, claims, env, gate) = fixture();
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected_service = service.clone();
    let expected_peer = peer.clone();
    let task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected_service).await;
        for (sequence, payload, response, expects_response) in [
            (3, vec![1, 2, 3], vec![7, 8], true),
            (4, vec![], vec![], true),
            (5, vec![9], vec![], false),
        ] {
            let mut frame = oci::read_frame(&mut server).await.unwrap();
            assert_eq!(frame.sequence, sequence);
            let Some(Body::Invoke(call)) = frame.body.take() else {
                panic!("expected invocation")
            };
            assert_eq!(call.kind, InvocationKind::Dispatch as i32);
            assert_eq!(call.caller.as_ref(), Some(&expected_peer));
            assert_eq!(call.token.len(), oci::SESSION_BYTES);
            assert_eq!(call.expects_response, expects_response);
            assert_eq!(call.measured_channel, [11; 32]);
            assert!(call.measured_until_ms > now_ms());
            assert_eq!(call.envelope.unwrap().payload.unwrap().to_vec(), payload);
            frame.body = Some(Body::InvokeResult(oci::OperationResult::from(Ok(response))));
            oci::write_frame(&mut server, &frame).await.unwrap();
        }
    });
    let mut live = ExternalGuest::start(
        client,
        service.clone(),
        vec!["actr.receive".into()],
        gate.clone(),
    )
    .await
    .unwrap();
    let ctx = DummyContext::new(service.clone()).with_request_id("one");
    let real = ctx.clone().with_caller_id(peer.clone());
    // A local context without an authenticated channel is insufficient.
    assert!(
        live.dispatch_authenticated(env.clone(), &real)
            .await
            .is_err()
    );
    let legacy = RpcEnvelope {
        payload: Some(vec![1; 72].into()),
        ..env.clone()
    };
    assert!(live.dispatch_authenticated(legacy, &real).await.is_err());
    for bad in [
        ctx.clone(),
        ctx.clone().with_caller_id(service),
        ctx.clone()
            .with_caller_id(ActrId::from_string_repr("3.other@example.test").unwrap()),
        real.clone().with_request_id("two"),
        DummyContext::new(peer.clone())
            .with_request_id("one")
            .with_caller_id(peer.clone()),
    ] {
        assert!(matches!(
            live.dispatch_with_verifier(env.clone(), &bad, |_, _, _| Ok((
                claims.clone(),
                [11; 32]
            )))
            .await,
            Err(ActrError::PermissionDenied(_))
        ));
    }
    assert_eq!(
        live.dispatch_with_verifier(env.clone(), &real, |_, _, _| Ok((claims.clone(), [11; 32])))
            .await
            .unwrap(),
        vec![7, 8]
    );
    let empty = RpcEnvelope {
        request_id: "two".into(),
        payload: Some(Vec::new().into()),
        ..env.clone()
    };
    assert!(
        live.dispatch_with_verifier(empty, &real.clone().with_request_id("two"), |_, _, _| {
            Ok((claims.clone(), [11; 32]))
        })
        .await
        .unwrap()
        .is_empty()
    );
    let tell = RpcEnvelope {
        direction: Some(Direction::Tell as i32),
        timeout_ms: 0,
        request_id: "three".into(),
        payload: Some(vec![9].into()),
        ..env.clone()
    };
    assert!(
        live.dispatch_with_verifier(tell, &real.with_request_id("three"), |_, _, _| {
            Ok((claims.clone(), [11; 32]))
        })
        .await
        .unwrap()
        .is_empty()
    );
    gate.close().unwrap();
    assert!(matches!(
        live.dispatch_with_verifier(env, &ctx.with_caller_id(peer), |_, _, _| Ok((
            claims.clone(),
            [11; 32]
        )))
        .await,
        Err(ActrError::PermissionDenied(_))
    ));
    task.await.unwrap();
}

async fn interrupt_exchange(close_gate: bool) {
    let (service, peer, claims, env, gate) = fixture();
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected = service.clone();
    let (sent, received) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected).await;
        let frame = oci::read_frame(&mut server).await.unwrap();
        assert!(matches!(frame.body, Some(Body::Invoke(_))));
        sent.send(()).unwrap();
        let mut byte = [0; 1];
        assert_eq!(server.read(&mut byte).await.unwrap(), 0);
    });
    let mut guest = ExternalGuest::start(client, service.clone(), vec![], gate.clone())
        .await
        .unwrap();
    let ctx = DummyContext::new(service)
        .with_request_id("one")
        .with_caller_id(peer);
    let alive = Arc::new(AtomicBool::new(true));
    let checker = alive.clone();
    let call = tokio::spawn(async move {
        let result = guest
            .dispatch_with_verifier(env, &ctx, |_, _, _| {
                if checker.load(Ordering::SeqCst) {
                    Ok((claims.clone(), [11; 32]))
                } else {
                    Err(denied())
                }
            })
            .await;
        (result, guest.connection.is_none())
    });
    tokio::time::timeout(Duration::from_secs(2), received)
        .await
        .unwrap()
        .unwrap();
    if close_gate {
        gate.close().unwrap();
    } else {
        alive.store(false, Ordering::SeqCst);
    }
    let (result, closed) = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(ActrError::DeliveryUncertain { .. })));
    assert!(closed);
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn close_cancels_in_flight_exchange_and_closes_socket() {
    interrupt_exchange(true).await;
}

#[tokio::test]
async fn dead_channel_cancels_in_flight_exchange_and_closes_socket() {
    interrupt_exchange(false).await;
}

#[tokio::test]
async fn report_expiry_cancels_an_in_flight_exchange() {
    let (service, peer, claims, mut env, _) = fixture();
    env.timeout_ms = 3_000;
    let gate = Arc::new(SessionGate::default());
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected = service.clone();
    let (sent, received) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected).await;
        let frame = oci::read_frame(&mut server).await.unwrap();
        assert!(matches!(frame.body, Some(Body::Invoke(_))));
        sent.send(()).unwrap();
        let mut byte = [0; 1];
        assert_eq!(server.read(&mut byte).await.unwrap(), 0);
    });
    let now = now_ms();
    gate.admit(Uuid::from_u128(1), [3; 32], [2; 16], None, now + 30_000, 4)
        .unwrap();
    let mut guest = ExternalGuest::start(client, service.clone(), vec![], gate.clone())
        .await
        .unwrap();
    gate.set_report_deadline(now_ms() + 500).unwrap();
    let ctx = DummyContext::new(service)
        .with_request_id("one")
        .with_caller_id(peer);
    let call = tokio::spawn(async move {
        let result = guest
            .dispatch_with_verifier(env, &ctx, |_, _, _| Ok((claims.clone(), [11; 32])))
            .await;
        (result, guest.connection.is_none())
    });
    tokio::time::timeout(Duration::from_secs(2), received)
        .await
        .unwrap()
        .unwrap();
    let (result, closed) = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(ActrError::DeliveryUncertain { .. })));
    assert!(closed);
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn fresh_channel_proof_keeps_a_call_alive() {
    use std::sync::RwLock;

    let (service, peer, mut claims, mut env, gate) = fixture();
    let now = now_ms();
    claims.issued_at_ms = now - 1;
    claims.not_after_ms = now + 500;
    env.timeout_ms = 1_500;
    let shared_claims = Arc::new(RwLock::new(claims.clone()));
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected = service.clone();
    let (started, received) = oneshot::channel();
    let (finish, released) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected).await;
        let mut frame = oci::read_frame(&mut server).await.unwrap();
        assert!(matches!(frame.body, Some(Body::Invoke(_))));
        started.send(()).unwrap();
        released.await.unwrap();
        frame.body = Some(Body::InvokeResult(oci::OperationResult::from(Ok(vec![9]))));
        oci::write_frame(&mut server, &frame).await.unwrap();
    });
    let mut guest = ExternalGuest::start(client, service.clone(), vec![], gate)
        .await
        .unwrap();
    let ctx = DummyContext::new(service)
        .with_request_id("one")
        .with_caller_id(peer);
    let current = shared_claims.clone();
    let call = tokio::spawn(async move {
        guest
            .dispatch_with_verifier(env, &ctx, |_, _, _| {
                Ok((current.read().unwrap().clone(), [11; 32]))
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), received)
        .await
        .unwrap()
        .unwrap();
    claims.issued_at_ms = now;
    claims.not_after_ms = now + 4_000;
    claims.request_digest = vec![8; 32];
    *shared_claims.write().unwrap() = claims;
    tokio::time::sleep(Duration::from_millis(700)).await;
    finish.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        vec![9]
    );
    server_task.await.unwrap();
}

#[tokio::test]
async fn channel_proof_does_not_extend_request_timeout() {
    let (service, peer, claims, mut env, gate) = fixture();
    env.timeout_ms = 500;
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected = service.clone();
    let (sent, received) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected).await;
        let frame = oci::read_frame(&mut server).await.unwrap();
        assert!(matches!(frame.body, Some(Body::Invoke(_))));
        sent.send(()).unwrap();
        let mut byte = [0; 1];
        assert_eq!(server.read(&mut byte).await.unwrap(), 0);
    });
    let mut guest = ExternalGuest::start(client, service.clone(), vec![], gate)
        .await
        .unwrap();
    let ctx = DummyContext::new(service)
        .with_request_id("one")
        .with_caller_id(peer);
    let call = tokio::spawn(async move {
        guest
            .dispatch_with_verifier(env, &ctx, |_, _, _| Ok((claims.clone(), [11; 32])))
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), received)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), call)
            .await
            .unwrap()
            .unwrap(),
        Err(ActrError::DeliveryUncertain { .. })
    ));
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn guest_cannot_make_host_requests() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let service = ActrId::from_string_repr("2.service@example.test").unwrap();
    let mut guest = ExternalGuest {
        service: service.clone(),
        gate: Arc::default(),
        connection: Some(client),
        token: vec![4; 16],
        sequence: 6,
        dependencies: BTreeMap::new(),
        last_guest_sequence: None,
    };
    let task = tokio::spawn(async move {
        let mut frame = oci::read_frame(&mut server).await.unwrap();
        frame.body = Some(Body::HostRequest(oci::HostRequest::default()));
        oci::write_frame(&mut server, &frame).await.unwrap();
    });
    assert!(matches!(
        guest
            .invoke(InvocationKind::Dispatch, None, service, None)
            .await,
        Err(ActrError::DeliveryUncertain { .. })
    ));
    assert!(guest.connection.is_none());
    task.await.unwrap();
}

#[tokio::test]
async fn wrong_sequence_irrevocably_closes_a_session() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let mut guest = ExternalGuest {
        service: ActrId::from_string_repr("2.service@example.test").unwrap(),
        gate: Arc::default(),
        connection: Some(client),
        token: vec![4; 16],
        sequence: 6,
        dependencies: BTreeMap::new(),
        last_guest_sequence: None,
    };
    let task = tokio::spawn(async move {
        let mut call = oci::read_frame(&mut server).await.unwrap();
        call.sequence += 1;
        oci::write_frame(&mut server, &call).await.unwrap()
    });
    assert!(guest.exchange(Body::Shutdown(oci::Empty {})).await.is_err());
    assert!(guest.connection.is_none());
    task.await.unwrap();
}

#[tokio::test]
async fn wrong_session_token_irrevocably_closes_a_session() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let mut guest = ExternalGuest {
        service: ActrId::from_string_repr("2.service@example.test").unwrap(),
        gate: Arc::default(),
        connection: Some(client),
        token: vec![4; 16],
        sequence: 6,
        dependencies: BTreeMap::new(),
        last_guest_sequence: None,
    };
    let task = tokio::spawn(async move {
        let mut call = oci::read_frame(&mut server).await.unwrap();
        call.session[0] ^= 1;
        oci::write_frame(&mut server, &call).await.unwrap()
    });
    assert!(guest.exchange(Body::Shutdown(oci::Empty {})).await.is_err());
    assert!(guest.connection.is_none());
    task.await.unwrap();
}

#[tokio::test]
async fn rejects_changed_capabilities_before_start() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let worker = tokio::spawn(async move {
        let mut call = oci::read_frame(&mut peer).await.unwrap();
        call.body = Some(Body::HelloAck(oci::HelloAck {
            major: oci::MAJOR,
            minor: oci::MINOR,
            capabilities: vec!["other".into()],
        }));
        oci::write_frame(&mut peer, &call).await.unwrap();
    });
    assert!(
        ExternalGuest::start(
            stream,
            ActrId::from_string_repr("2.service@example.test").unwrap(),
            vec!["actr.receive".into()],
            Arc::default(),
        )
        .await
        .is_err()
    );
    worker.await.unwrap();
}

type RecordedCalls = Arc<tokio::sync::Mutex<Vec<(ActrId, String, Vec<u8>)>>>;

#[derive(Clone)]
struct RecordingCallContext {
    inner: DummyContext,
    calls: RecordedCalls,
}

#[async_trait::async_trait]
impl actr_framework::Context for RecordingCallContext {
    fn self_id(&self) -> &ActrId {
        self.inner.self_id()
    }
    fn caller_id(&self) -> Option<&ActrId> {
        self.inner.caller_id()
    }
    fn request_id(&self) -> &str {
        self.inner.request_id()
    }
    async fn call<R: actr_protocol::RpcRequest>(
        &self,
        target: &actr_framework::Dest,
        request: R,
        timeout_ms: i64,
    ) -> ActrResult<R::Response> {
        self.inner.call(target, request, timeout_ms).await
    }
    async fn tell<R: actr_protocol::RpcRequest>(
        &self,
        target: &actr_framework::Dest,
        message: R,
    ) -> ActrResult<()> {
        self.inner.tell(target, message).await
    }
    async fn register_stream<F>(&self, stream_id: String, callback: F) -> ActrResult<()>
    where
        F: Fn(
                actr_protocol::DataChunk,
                ActrId,
            ) -> actr_framework::MaybeSendBoxFuture<'static, ActrResult<()>>
            + actr_framework::MaybeSendSync
            + 'static,
    {
        self.inner.register_stream(stream_id, callback).await
    }
    async fn unregister_stream(&self, stream_id: &str) -> ActrResult<()> {
        self.inner.unregister_stream(stream_id).await
    }
    async fn send_data_chunk(
        &self,
        target: &actr_framework::Dest,
        chunk: actr_protocol::DataChunk,
        payload_type: actr_protocol::PayloadType,
    ) -> ActrResult<()> {
        self.inner
            .send_data_chunk(target, chunk, payload_type)
            .await
    }
    async fn discover_route_candidate(
        &self,
        target_type: &actr_protocol::ActrType,
    ) -> ActrResult<ActrId> {
        self.inner.discover_route_candidate(target_type).await
    }
    async fn call_raw(
        &self,
        target: &ActrId,
        route_key: &str,
        payload: bytes::Bytes,
        _timeout_ms: i64,
    ) -> ActrResult<bytes::Bytes> {
        self.calls
            .lock()
            .await
            .push((target.clone(), route_key.to_owned(), payload.to_vec()));
        Ok(bytes::Bytes::from_static(b"search-ok"))
    }
    async fn register_media_track<F>(&self, track_id: String, callback: F) -> ActrResult<()>
    where
        F: Fn(
                actr_framework::MediaSample,
                ActrId,
            ) -> futures_util::future::BoxFuture<'static, ActrResult<()>>
            + Send
            + Sync
            + 'static,
    {
        self.inner.register_media_track(track_id, callback).await
    }
    async fn unregister_media_track(&self, track_id: &str) -> ActrResult<()> {
        self.inner.unregister_media_track(track_id).await
    }
    async fn send_media_sample(
        &self,
        target: &actr_framework::Dest,
        track_id: &str,
        sample: actr_framework::MediaSample,
    ) -> ActrResult<()> {
        self.inner.send_media_sample(target, track_id, sample).await
    }
    async fn add_media_track(
        &self,
        target: &actr_framework::Dest,
        track_id: &str,
        codec: &str,
        media_type: &str,
    ) -> ActrResult<()> {
        self.inner
            .add_media_track(target, track_id, codec, media_type)
            .await
    }
    async fn remove_media_track(
        &self,
        target: &actr_framework::Dest,
        track_id: &str,
    ) -> ActrResult<()> {
        self.inner.remove_media_track(target, track_id).await
    }
}

fn search_deps() -> (ActrId, BTreeMap<String, ExternalDependencyGrant>) {
    let target = ActrId::from_string_repr("4.service@example.test").unwrap();
    let deps = BTreeMap::from([(
        "search".to_owned(),
        ExternalDependencyGrant {
            target: target.clone(),
            routes: BTreeSet::from(["actrium.websearch.v1.WebSearchService.Search".to_owned()]),
        },
    )]);
    (target, deps)
}

#[tokio::test]
async fn forwards_authorized_host_call_and_denies_unauthorized_alias_or_route() {
    let (service, peer, claims, env, gate) = fixture();
    let (search_target, deps) = search_deps();
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected_service = service.clone();
    let server_task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected_service).await;
        let frame = oci::read_frame(&mut server).await.unwrap();
        let session = frame.session.clone();
        let inv_seq = frame.sequence;
        let Some(Body::Invoke(inv)) = frame.body else {
            panic!("expected Invoke");
        };
        // 1. Authorized Call succeeds
        oci::write_frame(
            &mut server,
            &Frame {
                session: session.clone(),
                sequence: 1,
                body: Some(Body::HostRequest(HostRequest {
                    token: inv.token.clone(),
                    operation: HostOperation::Call as i32,
                    alias: "search".into(),
                    route: "actrium.websearch.v1.WebSearchService.Search".into(),
                    payload: b"query".to_vec(),
                    ..Default::default()
                })),
            },
        )
        .await
        .unwrap();
        let res = oci::read_frame(&mut server).await.unwrap();
        assert_eq!(res.sequence, 1);
        let Some(Body::HostResult(op)) = res.body else {
            panic!("expected HostResult");
        };
        assert_eq!(op.into_actr_result().unwrap(), b"search-ok");
        // 2. Unauthorized alias returns PermissionDenied without closing socket
        oci::write_frame(
            &mut server,
            &Frame {
                session: session.clone(),
                sequence: 2,
                body: Some(Body::HostRequest(HostRequest {
                    token: inv.token.clone(),
                    operation: HostOperation::Call as i32,
                    alias: "other".into(),
                    route: "actrium.websearch.v1.WebSearchService.Search".into(),
                    ..Default::default()
                })),
            },
        )
        .await
        .unwrap();
        let res = oci::read_frame(&mut server).await.unwrap();
        let Some(Body::HostResult(op)) = res.body else {
            panic!("expected HostResult");
        };
        assert!(matches!(
            op.into_actr_result(),
            Err(ActrError::PermissionDenied(_))
        ));
        // 3. Unauthorized route returns PermissionDenied without closing socket
        oci::write_frame(
            &mut server,
            &Frame {
                session: session.clone(),
                sequence: 3,
                body: Some(Body::HostRequest(HostRequest {
                    token: inv.token.clone(),
                    operation: HostOperation::Call as i32,
                    alias: "search".into(),
                    route: "actrium.websearch.v1.WebSearchService.Other".into(),
                    ..Default::default()
                })),
            },
        )
        .await
        .unwrap();
        let res = oci::read_frame(&mut server).await.unwrap();
        let Some(Body::HostResult(op)) = res.body else {
            panic!("expected HostResult");
        };
        assert!(matches!(
            op.into_actr_result(),
            Err(ActrError::PermissionDenied(_))
        ));
        // Finally reply to Dispatch
        oci::write_frame(
            &mut server,
            &Frame {
                session,
                sequence: inv_seq,
                body: Some(Body::InvokeResult(oci::OperationResult::from(Ok(
                    b"done".to_vec()
                )))),
            },
        )
        .await
        .unwrap();
    });
    let mut guest = ExternalGuest::start_with_dependencies(
        client,
        service.clone(),
        vec!["actr.call".into(), "actr.receive".into()],
        gate,
        deps,
    )
    .await
    .unwrap();
    let calls = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let ctx = RecordingCallContext {
        inner: DummyContext::new(service)
            .with_request_id("one")
            .with_caller_id(peer),
        calls: calls.clone(),
    };
    let reply = guest
        .dispatch_with_verifier(env, &ctx, |_, _, _| Ok((claims.clone(), [11; 32])))
        .await
        .unwrap();
    assert_eq!(reply, b"done");
    let recorded = calls.lock().await;
    assert_eq!(
        *recorded,
        vec![(
            search_target,
            "actrium.websearch.v1.WebSearchService.Search".to_owned(),
            b"query".to_vec(),
        )]
    );
    server_task.await.unwrap();
}

async fn assert_host_request_closes_socket(bad_case: u8) {
    let (service, peer, claims, env, gate) = fixture();
    let (_, deps) = search_deps();
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected_service = service.clone();
    let server_task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected_service).await;
        let frame = oci::read_frame(&mut server).await.unwrap();
        let session = frame.session.clone();
        let Some(Body::Invoke(inv)) = frame.body else {
            panic!("expected Invoke");
        };
        if bad_case == 1 {
            // Prime sequence 2 first, then replay sequence 2
            oci::write_frame(
                &mut server,
                &Frame {
                    session: session.clone(),
                    sequence: 2,
                    body: Some(Body::HostRequest(HostRequest {
                        token: inv.token.clone(),
                        operation: HostOperation::Call as i32,
                        alias: "search".into(),
                        route: "actrium.websearch.v1.WebSearchService.Search".into(),
                        ..Default::default()
                    })),
                },
            )
            .await
            .unwrap();
            let _ = oci::read_frame(&mut server).await.unwrap();
        }
        let (seq, token, op) = match bad_case {
            0 => (1, vec![0; 16], HostOperation::Call),
            1 => (2, inv.token.clone(), HostOperation::Call),
            _ => (1, inv.token.clone(), HostOperation::Https),
        };
        oci::write_frame(
            &mut server,
            &Frame {
                session,
                sequence: seq,
                body: Some(Body::HostRequest(HostRequest {
                    token,
                    operation: op as i32,
                    alias: "search".into(),
                    route: "actrium.websearch.v1.WebSearchService.Search".into(),
                    ..Default::default()
                })),
            },
        )
        .await
        .unwrap();
        let mut byte = [0; 1];
        assert_eq!(server.read(&mut byte).await.unwrap(), 0);
    });
    let mut guest = ExternalGuest::start_with_dependencies(
        client,
        service.clone(),
        vec!["actr.call".into(), "actr.receive".into()],
        gate,
        deps,
    )
    .await
    .unwrap();
    let ctx = RecordingCallContext {
        inner: DummyContext::new(service)
            .with_request_id("one")
            .with_caller_id(peer),
        calls: Arc::default(),
    };
    let res = guest
        .dispatch_with_verifier(env, &ctx, |_, _, _| Ok((claims.clone(), [11; 32])))
        .await;
    assert!(matches!(res, Err(ActrError::DeliveryUncertain { .. })));
    assert!(guest.connection.is_none());
    server_task.await.unwrap();
}

#[tokio::test]
async fn wrong_token_non_monotonic_sequence_and_https_op_close_socket() {
    assert_host_request_closes_socket(0).await;
    assert_host_request_closes_socket(1).await;
    assert_host_request_closes_socket(2).await;
}

#[tokio::test]
async fn rejects_dependencies_without_actr_call_capability() {
    let (service, _, _, _, gate) = fixture();
    let (_, deps) = search_deps();
    let (client, _server) = UnixStream::pair().unwrap();
    let err = match ExternalGuest::start_with_dependencies(
        client,
        service,
        vec!["actr.receive".into()],
        gate,
        deps,
    )
    .await
    {
        Ok(_) => panic!("expected PermissionDenied"),
        Err(err) => err,
    };
    assert!(matches!(err, ActrError::PermissionDenied(_)), "{err:?}");
}

#[tokio::test]
async fn guest_error_reply_propagates_and_keeps_connection_alive() {
    let (service, peer, claims, env, gate) = fixture();
    let (client, mut server) = UnixStream::pair().unwrap();
    let expected_service = service.clone();
    let server_task = tokio::spawn(async move {
        acknowledge_start(&mut server, &expected_service).await;
        let mut frame1 = oci::read_frame(&mut server).await.unwrap();
        assert_eq!(frame1.sequence, 3);
        frame1.body = Some(Body::InvokeResult(oci::OperationResult::from(Err(
            ActrError::PermissionDenied("rejected by guest".into()),
        ))));
        oci::write_frame(&mut server, &frame1).await.unwrap();

        let mut frame2 = oci::read_frame(&mut server).await.unwrap();
        assert_eq!(frame2.sequence, 4);
        frame2.body = Some(Body::InvokeResult(oci::OperationResult::from(Ok(vec![
            42, 7,
        ]))));
        oci::write_frame(&mut server, &frame2).await.unwrap();
    });
    let mut guest = ExternalGuest::start(client, service.clone(), vec![], gate)
        .await
        .unwrap();
    let ctx = DummyContext::new(service)
        .with_request_id("one")
        .with_caller_id(peer);
    let err = guest
        .dispatch_with_verifier(env.clone(), &ctx, |_, _, _| Ok((claims.clone(), [11; 32])))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ActrError::PermissionDenied(ref msg) if msg == "rejected by guest"),
        "unexpected error: {err:?}"
    );
    assert!(guest.connection.is_some());

    let next_env = RpcEnvelope {
        request_id: "two".into(),
        ..env
    };
    let ok = guest
        .dispatch_with_verifier(next_env, &ctx.with_request_id("two"), |_, _, _| {
            Ok((claims.clone(), [11; 32]))
        })
        .await
        .unwrap();
    assert_eq!(ok, vec![42, 7]);
    server_task.await.unwrap();
}
