use super::*;

fn invocation() -> InvocationContext {
    InvocationContext {
        self_id: ActrId {
            realm: "test@example.org".into(),
            serial_number: 1,
        },
        caller_id: Some(ActrId {
            realm: "test@example.org".into(),
            serial_number: 2,
        }),
        request_id: "first".into(),
    }
}

fn rule() -> HttpsPermission {
    HttpsPermission {
        // Fail immediately if the transfer begins, without contacting a server.
        url: "invalid URL".into(),
        method: "POST".into(),
        required: false,
        data_classes: vec!["public".into()],
        streaming: true,
        bearer: false,
    }
}

fn permit() -> EgressPermit {
    EgressPermit {
        expires_at: Instant::now() + STREAM_LIFETIME,
        revocation: CancellationToken::new(),
        target: None,
    }
}

fn open(streams: &HttpsStreams, invocation: &InvocationContext) -> ActrResult<String> {
    streams.open(invocation, rule(), HeaderMap::new(), permit(), Vec::new())
}

#[tokio::test(start_paused = true)]
async fn first_valid_read_starts_the_request_and_unread_handles_expire() {
    let invocation = invocation();
    let streams = HttpsStreams::new(CancellationToken::new());
    let read = open(&streams, &invocation).unwrap();
    let unread = open(&streams, &invocation).unwrap();

    assert!(streams.read(&invocation, &unread, 1).is_err());
    tokio::task::yield_now().await;
    assert!(
        streams.entries.lock().unwrap()[&unread]
            .access
            .progress
            .lock()
            .unwrap()
            .outcome
            .is_none()
    );
    let (first, _) = streams.read(&invocation, &read, 0).unwrap();
    assert!(first.data.is_empty() && !first.finished && first.next_cursor == 0);
    tokio::task::yield_now().await;
    assert!(matches!(
        streams.read(&invocation, &read, 0),
        Err(ActrError::PermissionDenied(message)) if message.contains("invalid signed HTTPS URL")
    ));
    assert_eq!(streams.slots.available_permits(), MAX_STREAMS - 1);
    streams.entries.lock().unwrap()[&read]
        .access
        .revocation
        .cancel();
    tokio::task::yield_now().await;
    assert!(streams.entries.lock().unwrap()[&read].reader.is_none());
    assert!(matches!(
        streams.read(&invocation, &read, 0),
        Err(ActrError::PermissionDenied(message)) if message == "invalid signed HTTPS URL"
    ));

    tokio::time::advance(ACTIVATION_TIMEOUT + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert!(!streams.entries.lock().unwrap().contains_key(&unread));
    assert!(streams.entries.lock().unwrap().contains_key(&read));
    assert_eq!(streams.slots.available_permits(), MAX_STREAMS);
}

#[tokio::test(start_paused = true)]
async fn close_releases_a_reservation_only_after_its_worker_exits() {
    let invocation = invocation();
    let disconnect = CancellationToken::new();
    let streams = HttpsStreams::new(disconnect.clone());
    let handles: Vec<_> = (0..MAX_STREAMS)
        .map(|_| open(&streams, &invocation).unwrap())
        .collect();

    streams.close(&invocation, &handles[0]).unwrap();
    assert!(matches!(
        open(&streams, &invocation),
        Err(ActrError::PermissionDenied(message)) if message.contains("concurrency limit")
    ));
    tokio::task::yield_now().await;
    open(&streams, &invocation).unwrap();
    disconnect.cancel();
    tokio::task::yield_now().await;
    assert_eq!(streams.slots.available_permits(), MAX_STREAMS);
    assert!(streams.entries.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn completed_transfers_release_slots_and_retained_handles_are_bounded() {
    let invocation = invocation();
    let streams = HttpsStreams::new(CancellationToken::new());
    let mut retained = Vec::new();
    for _ in 0..MAX_HANDLES {
        let handle = open(&streams, &invocation).unwrap();
        streams.read(&invocation, &handle, 0).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(streams.slots.available_permits(), MAX_STREAMS);
        retained.push(handle);
    }
    assert!(matches!(
        open(&streams, &invocation),
        Err(ActrError::PermissionDenied(message)) if message.contains("handle limit")
    ));
    streams.close(&invocation, &retained[0]).unwrap();
    open(&streams, &invocation).unwrap();
}

fn access(permit: EgressPermit) -> Arc<StreamAccess> {
    Arc::new(StreamAccess {
        abort: CancellationToken::new(),
        disconnect: CancellationToken::new(),
        revocation: permit.revocation,
        deadline: permit.expires_at,
        progress: Mutex::default(),
    })
}

struct UpstreamPost {
    streams: HttpsStreams,
    caller: InvocationContext,
    handle: String,
    queued: Arc<StreamAccess>,
    revocation: CancellationToken,
    server: tokio::task::JoinHandle<()>,
}

async fn start_post() -> UpstreamPost {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let root = reqwest::Certificate::from_der(cert.cert.der()).unwrap();
    let key = rustls_pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into());
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (received, acknowledged) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let mut reader = BufReader::new(acceptor.accept(socket).await.unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, "POST /events HTTP/1.1\r\n");
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = [0; 4];
        reader.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"test");
        received.send(()).unwrap();
        // Withhold the headers until the worker cancels the transport.
        let _ = reader.read_u8().await;
    });

    let caller = invocation();
    let grant = permit();
    let revoke = grant.revocation.clone();
    let mut streams = HttpsStreams::new(CancellationToken::new());
    streams.fixture = Some(Arc::new(crate::egress::HttpsFixture { address, root }));
    let mut post = rule();
    post.url = format!("https://localhost:{}/events", address.port());
    let handle = streams
        .open(&caller, post, HeaderMap::new(), grant, b"test".to_vec())
        .unwrap();
    let (first, queued) = streams.read(&caller, &handle, 0).unwrap();
    assert!(first.data.is_empty() && !first.finished && first.next_cursor == 0);
    tokio::time::timeout(Duration::from_secs(10), acknowledged)
        .await
        .unwrap()
        .unwrap();
    UpstreamPost {
        streams,
        caller,
        handle,
        queued,
        revocation: revoke,
        server,
    }
}

#[tokio::test]
async fn revoking_a_post_acknowledged_by_the_upstream_preserves_its_id() {
    let UpstreamPost {
        streams,
        caller,
        handle,
        queued,
        revocation,
        server,
    } = start_post().await;
    revocation.cancel();
    let Err(ActrError::DeliveryUncertain { operation_id, .. }) = queued.check() else {
        panic!("queued read lost the upstream POST's operation ID");
    };
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(streams.read(&caller, &handle, 0),
            Err(ActrError::DeliveryUncertain { operation_id: id, .. }) if id == operation_id));
    }
    streams.close(&caller, &handle).unwrap();
}

#[tokio::test]
async fn cancelled_rpc_can_close_an_active_upstream_and_release_its_slot() {
    use crate::oci::workload::prepare_host_request;
    use crate::request_scope::{CancelReason, RequestScope};
    use actr_protocol::oci::{HostOperation, HostRequest, SESSION_BYTES};

    let UpstreamPost {
        streams,
        caller,
        handle,
        server,
        ..
    } = start_post().await;
    let token = vec![1; SESSION_BYTES];
    let scope = RequestScope::root(10_000);
    scope.cancel(CancelReason::CallerDropped);
    let close = HostRequest {
        token: token.clone(),
        operation: HostOperation::HttpsStreamClose as i32,
        stream_id: handle,
        ..Default::default()
    };
    assert_eq!(streams.slots.available_permits(), MAX_STREAMS - 1);
    assert_eq!(
        prepare_host_request(&close, &token, scope.is_active(), Some(&streams), &caller).unwrap(),
        None,
    );

    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("SSE transport must close promptly")
        .unwrap();
    // The transport and the worker may finish in either order.
    let all_slots = tokio::time::timeout(
        Duration::from_secs(5),
        streams.slots.acquire_many(MAX_STREAMS as u32),
    )
    .await
    .expect("SSE worker must release its slot")
    .unwrap();
    drop(all_slots);

    let next_scope = RequestScope::root(10_000);
    let next_token = vec![2; SESSION_BYTES];
    let open = HostRequest {
        token: next_token.clone(),
        operation: HostOperation::HttpsStreamOpen as i32,
        ..Default::default()
    };
    assert_eq!(
        prepare_host_request(
            &open,
            &next_token,
            next_scope.is_active(),
            Some(&streams),
            &caller
        )
        .unwrap(),
        Some(HostOperation::HttpsStreamOpen),
    );
}

#[test]
fn cancelled_rpc_only_allows_owned_close_with_the_current_token() {
    use crate::oci::workload::prepare_host_request;
    use crate::request_scope::{CancelReason, RequestScope};
    use actr_protocol::oci::{HostOperation, HostRequest, SESSION_BYTES};

    let caller = invocation();
    let streams = HttpsStreams::new(CancellationToken::new());
    let scope = RequestScope::root(10_000);
    scope.cancel(CancelReason::CallerDropped);
    let token = vec![1; SESSION_BYTES];
    let access = access(permit());
    streams.entries.lock().unwrap().insert(
        "stream".into(),
        Stream {
            caller: caller.caller_id.clone().unwrap(),
            owner: caller.self_id.clone(),
            access: Arc::clone(&access),
            reader: None,
            retained_until: None,
        },
    );
    let mut request = HostRequest {
        token: token.clone(),
        operation: HostOperation::HttpsStreamClose as i32,
        stream_id: "stream".into(),
        ..Default::default()
    };
    let dispatch = |request: &HostRequest, token: &[u8], invocation: &InvocationContext| {
        prepare_host_request(
            request,
            token,
            scope.is_active(),
            Some(&streams),
            invocation,
        )
    };
    assert!(matches!(
        dispatch(&request, &[2; SESSION_BYTES], &caller),
        Err(ActrError::PermissionDenied(_))
    ));
    let mut stranger = caller.clone();
    stranger.caller_id.as_mut().unwrap().serial_number += 1;
    assert!(matches!(
        dispatch(&request, &token, &stranger),
        Err(ActrError::PermissionDenied(_))
    ));
    stranger = caller.clone();
    stranger.self_id.serial_number += 1;
    assert!(matches!(
        dispatch(&request, &token, &stranger),
        Err(ActrError::PermissionDenied(_))
    ));

    for operation in [
        HostOperation::HttpsStreamOpen,
        HostOperation::HttpsStreamRead,
    ] {
        request.operation = operation as i32;
        assert!(matches!(
            dispatch(&request, &token, &caller),
            Err(ActrError::TimedOut)
        ));
    }
    assert!(!access.abort.is_cancelled());

    request.operation = HostOperation::HttpsStreamClose as i32;
    for _ in 0..2 {
        assert_eq!(dispatch(&request, &token, &caller).unwrap(), None);
    }
    assert!(access.abort.is_cancelled());
}

#[test]
fn grant_loss_preserves_the_recorded_delivery_outcome() {
    let before_send = access(permit());
    before_send.revocation.cancel();
    assert!(matches!(
        before_send.prepare_dispatch(true),
        Err(ActrError::PermissionDenied(_))
    ));
    assert!(before_send.progress.lock().unwrap().dispatch_id.is_none());

    let sent = access(permit());
    let id = sent.prepare_dispatch(true).unwrap().unwrap();
    sent.revocation.cancel();
    for _ in 0..2 {
        assert!(matches!(
            sent.check(),
            Err(ActrError::DeliveryUncertain { operation_id, .. }) if operation_id == id
        ));
        sent.finish(Ok(()));
    }

    let pre_send_failure = access(permit());
    pre_send_failure.prepare_dispatch(true).unwrap();
    pre_send_failure.finish(Err(denied("HTTPS request failed before sending")));
    pre_send_failure.revocation.cancel();
    assert!(matches!(
        pre_send_failure.check(),
        Err(ActrError::PermissionDenied(message)) if message == "HTTPS request failed before sending"
    ));

    let successful = access(permit());
    let id = successful.prepare_dispatch(true).unwrap().unwrap();
    successful.finish(Ok(()));
    successful.revocation.cancel();
    assert!(matches!(
        successful.check(),
        Err(ActrError::DeliveryUncertain { operation_id, .. }) if operation_id == id
    ));
    assert!(matches!(
        successful.progress.lock().unwrap().outcome,
        Some(Ok(()))
    ));
}

#[tokio::test(start_paused = true)]
async fn expired_delivery_result_is_owner_bound_and_bounded() {
    let invocation = invocation();
    let mut stranger = invocation.clone();
    stranger.caller_id.as_mut().unwrap().serial_number += 1;

    for completed in [false, true] {
        let streams = HttpsStreams::new(CancellationToken::new());
        let mut short_permit = permit();
        short_permit.expires_at = Instant::now() + Duration::from_secs(1);
        let access = access(short_permit);
        let id = access.prepare_dispatch(true).unwrap().unwrap();
        let (send, chunks) = mpsc::channel(1);
        send.try_send(Bytes::from_static(b"data: unread\n\n"))
            .unwrap();
        if completed {
            access.finish(Ok(()));
        }
        drop(send);
        streams.entries.lock().unwrap().insert(
            "stream".into(),
            Stream {
                caller: invocation.caller_id.clone().unwrap(),
                owner: invocation.self_id.clone(),
                access,
                reader: Some(StreamReader {
                    activation: None,
                    chunks,
                    previous: None,
                    next_cursor: 0,
                }),
                retained_until: None,
            },
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let assert_unavailable_result = || {
            assert!(matches!(
                streams.read(&invocation, "stream", 0),
                Err(ActrError::DeliveryUncertain { operation_id, .. }) if operation_id == id
            ));
        };
        assert_unavailable_result();
        let until = reclaim(&streams.entries, "stream", true).unwrap();
        assert!(streams.entries.lock().unwrap()["stream"].reader.is_none());
        assert_unavailable_result();
        assert!(matches!(
            streams.read(&stranger, "stream", 0),
            Err(ActrError::PermissionDenied(_))
        ));

        tokio::time::advance(until - Instant::now()).await;
        assert!(matches!(
            streams.read(&invocation, "stream", 0),
            Err(ActrError::PermissionDenied(_))
        ));
    }
}

#[tokio::test]
async fn read_replay_and_queued_reply_preserve_ownership_and_revocation() {
    use tokio::io::AsyncReadExt;

    let mut invocation = invocation();
    let streams = HttpsStreams::new(CancellationToken::new());
    let (send, chunks) = mpsc::channel(2);
    let access = access(permit());
    streams.entries.lock().unwrap().insert(
        "stream".into(),
        Stream {
            caller: invocation.caller_id.clone().unwrap(),
            owner: invocation.self_id.clone(),
            access: Arc::clone(&access),
            reader: Some(StreamReader {
                activation: None,
                chunks,
                previous: None,
                next_cursor: 0,
            }),
            retained_until: None,
        },
    );
    assert_eq!(
        streams
            .read(&invocation, "stream", 0)
            .unwrap()
            .0
            .next_cursor,
        0
    );
    send.try_send(Bytes::from_static(b"data: first\n\n"))
        .unwrap();
    let (first, queued_access) = streams.read(&invocation, "stream", 0).unwrap();
    assert!(!first.finished);
    assert_eq!(first.data, b"data: first\n\n"[..]);
    invocation.request_id = "second".into();
    assert_eq!(streams.read(&invocation, "stream", 0).unwrap().0, first);
    let mut stranger = invocation.clone();
    stranger.caller_id.as_mut().unwrap().serial_number = 3;
    assert!(streams.read(&stranger, "stream", 1).is_err());
    assert!(streams.close(&stranger, "stream").is_err());
    assert!(!access.abort.is_cancelled());

    send.try_send(Bytes::from_static(b"data: tail\n\n"))
        .unwrap();
    access.finish(Ok(()));
    drop(send);
    let (tail, _) = streams
        .read(&invocation, "stream", first.next_cursor)
        .unwrap();
    assert_eq!(tail.data, b"data: tail\n\n"[..]);
    let (end, _) = streams
        .read(&invocation, "stream", tail.next_cursor)
        .unwrap();
    assert!(end.finished);
    assert_eq!(
        streams
            .read(&invocation, "stream", tail.next_cursor)
            .unwrap()
            .0,
        end
    );

    // A success already waiting for a writable socket becomes a normal error reply.
    let session = vec![1; actr_protocol::oci::SESSION_BYTES];
    let (complete, receipt) = oneshot::channel();
    let outgoing = crate::oci::streams::Outbound {
        frame: actr_protocol::oci::Frame {
            sequence: 42,
            session: session.clone(),
            body: Some(actr_protocol::oci::Body::HostResult(
                Ok::<_, ActrError>(first.data.to_vec()).into(),
            )),
        },
        complete,
        stream_access: Some(queued_access),
    };
    let (queue, receive) = mpsc::channel(2);
    let writer = crate::oci::streams::Writer {
        token: session.clone(),
        queue,
    };
    assert!(writer.queue.try_send(outgoing).is_ok());
    let following = writer
        .enqueue(writer.frame(
            43,
            actr_protocol::oci::Body::HostResult(Ok::<_, ActrError>(b"following".to_vec()).into()),
        ))
        .unwrap();
    let (host, mut guest) = tokio::net::UnixStream::pair().unwrap();
    host.writable().await.unwrap();
    let filler = [0; 4096];
    let mut pending_bytes = 0;
    loop {
        match host.try_write(&filler) {
            Ok(written) if written > 0 => pending_bytes += written,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            other => panic!("could not fill the IPC socket: {other:?}"),
        }
    }
    assert!(pending_bytes > 0);
    let (_host_read, host_write) = host.into_split();
    let mut write_task = std::pin::pin!(crate::oci::workload::write_frames(
        host_write,
        receive,
        CancellationToken::new(),
    ));
    assert!(futures_util::poll!(&mut write_task).is_pending());
    assert_eq!(writer.queue.capacity(), 1);
    access.revocation.cancel();
    drop(writer);
    tokio::join!(write_task, async {
        guest.read_exact(&mut vec![0; pending_bytes]).await.unwrap();
        let frame = actr_protocol::oci::read_frame(&mut guest).await.unwrap();
        assert_eq!(frame.sequence, 42);
        assert_eq!(frame.session, session);
        let Some(actr_protocol::oci::Body::HostResult(result)) = frame.body else {
            panic!("expected HostResult");
        };
        assert!(matches!(
            result.into_actr_result(),
            Err(ActrError::PermissionDenied(_))
        ));
        receipt.await.unwrap();
        let frame = actr_protocol::oci::read_frame(&mut guest).await.unwrap();
        assert_eq!(frame.sequence, 43);
        let Some(actr_protocol::oci::Body::HostResult(result)) = frame.body else {
            panic!("expected HostResult");
        };
        assert_eq!(result.into_actr_result().unwrap(), b"following");
        following.await.unwrap();
    });

    assert!(
        streams
            .read(&invocation, "stream", tail.next_cursor)
            .is_err()
    );
    streams.close(&invocation, "stream").unwrap();
    assert!(access.abort.is_cancelled());
    assert!(streams.read(&invocation, "stream", 1).is_err());
}
