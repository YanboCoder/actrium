//! Instance-wide stream subscriptions and bounded Guest callback delivery.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actr_config::OciRuntimeConfig;
use actr_framework::{Context as _, Dest};
use actr_pack::oci::{STREAM_RECEIVE, STREAM_SEND};
use actr_protocol::oci as wire;
use actr_protocol::{ActrError, ActrId, ActrResult, DataChunk, PayloadType, transport_control};
use prost::Message;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::context::RuntimeContext;
use crate::inbound::DataChunkRegistry;
use crate::request_scope::RequestScope;

use super::permissions::StreamAccess;

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Outbound {
    pub(super) frame: wire::Frame,
    pub(super) complete: oneshot::Sender<()>,
    pub(super) stream_access: Option<Arc<StreamAccess>>,
}

impl Outbound {
    pub(super) fn check_stream_access(&mut self) {
        if let Some(access) = &self.stream_access
            && let Err(error) = access.check()
        {
            self.frame.body = Some(wire::Body::HostResult(Err::<Vec<u8>, _>(error).into()));
        }
    }
}

#[derive(Clone)]
pub(super) struct Writer {
    pub(super) token: Vec<u8>,
    pub(super) queue: mpsc::Sender<Outbound>,
}

impl Writer {
    pub(super) fn enqueue(&self, frame: wire::Frame) -> ActrResult<oneshot::Receiver<()>> {
        self.enqueue_checked(frame, None)
    }

    pub(super) fn enqueue_checked(
        &self,
        frame: wire::Frame,
        stream_access: Option<Arc<StreamAccess>>,
    ) -> ActrResult<oneshot::Receiver<()>> {
        let (complete, receipt) = oneshot::channel();
        self.queue
            .try_send(Outbound {
                frame,
                complete,
                stream_access,
            })
            .map_err(|_| disconnected())?;
        Ok(receipt)
    }

    pub(super) fn frame(&self, sequence: u64, body: wire::Body) -> wire::Frame {
        wire::Frame {
            session: self.token.clone(),
            sequence,
            body: Some(body),
        }
    }
}

pub(super) struct Streams {
    writer: Writer,
    disconnect: CancellationToken,
    slots: Semaphore,
    subscription_slots: Arc<Semaphore>,
    state: Mutex<State>,
    permissions: StreamPermissions,
}

#[derive(Default)]
struct State {
    closed: bool,
    sequence: u64,
    pending: HashMap<u64, oneshot::Sender<wire::OperationResult>>,
    subscriptions: HashMap<String, Subscription>,
}

struct PendingDelivery<'a> {
    streams: &'a Streams,
    sequence: u64,
}

impl Drop for PendingDelivery<'_> {
    fn drop(&mut self) {
        self.streams
            .state
            .lock()
            .unwrap()
            .pending
            .remove(&self.sequence);
    }
}

struct Subscription {
    registry: Arc<DataChunkRegistry>,
    peer: ActrId,
    owner: Option<ActrId>,
    id: u64,
    slot: OwnedSemaphorePermit,
}

impl Subscription {
    fn unregister(self, stream_id: &str) -> ActrResult<()> {
        self.registry
            .unregister_for_caller(stream_id, Some(&self.peer))
    }
}

#[derive(Default)]
pub(super) struct StreamPermissions {
    peers: HashMap<ActrId, (bool, bool)>,
}

impl StreamPermissions {
    pub(super) fn new(
        config: &OciRuntimeConfig,
        capabilities: &[String],
        custom_policy: bool,
    ) -> anyhow::Result<Self> {
        let mut peers = HashMap::new();
        for grant in &config.streams {
            anyhow::ensure!(
                (grant.receive || grant.send)
                    && (!grant.receive || capabilities.iter().any(|c| c == STREAM_RECEIVE))
                    && (!grant.send
                        || (!custom_policy && capabilities.iter().any(|c| c == STREAM_SEND))),
                "OCI DataStream grant requires a signed capability and a compatible host policy"
            );
            let peer = ActrId::from_string_repr(&grant.peer)
                .map_err(|error| anyhow::anyhow!("invalid OCI DataStream peer: {error}"))?;
            anyhow::ensure!(
                peers.insert(peer, (grant.receive, grant.send)).is_none(),
                "duplicate OCI DataStream peer"
            );
        }
        Ok(Self { peers })
    }

    fn receiver(&self, context: &RuntimeContext) -> ActrResult<ActrId> {
        let candidates = || {
            self.peers
                .iter()
                .filter(|(peer, (receive, _))| {
                    *receive && *peer != context.self_id() && peer.realm == context.self_id().realm
                })
                .map(|(peer, _)| peer)
        };
        if let Some(caller) = context.caller_id()
            && candidates().any(|peer| peer == caller)
        {
            return Ok(caller.clone());
        }
        let mut peers = candidates();
        match (peers.next(), peers.next()) {
            (Some(peer), None) => Ok(peer.clone()),
            _ => Err(denied("OCI stream receiver requires one authorized peer")),
        }
    }

    fn can_send(&self, target: &ActrId, own: &ActrId) -> bool {
        target != own
            && target.realm == own.realm
            && self.peers.get(target).is_some_and(|(_, send)| *send)
    }
}

impl Streams {
    pub(super) fn new(
        writer: Writer,
        permissions: StreamPermissions,
        disconnect: CancellationToken,
    ) -> Self {
        Self {
            writer,
            disconnect,
            permissions,
            slots: Semaphore::new(wire::MAX_STREAM_DELIVERIES),
            subscription_slots: Arc::new(Semaphore::new(wire::MAX_STREAMS)),
            state: Mutex::default(),
        }
    }

    pub(super) fn register(
        self: &Arc<Self>,
        ctx: &RuntimeContext,
        request: wire::HostRequest,
    ) -> ActrResult<()> {
        let stream_id = request.stream_id;
        let id = request.subscription;
        if !wire::valid_stream_id(&stream_id) || id == 0 {
            return Err(ActrError::InvalidArgument(
                "invalid OCI stream subscription".into(),
            ));
        }
        let peer = self.permissions.receiver(ctx)?;
        let registry = ctx.stream_registry();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err(disconnected());
        }
        if let Some(previous) = state.subscriptions.get(&stream_id) {
            if previous.peer != peer || previous.owner.as_ref() != ctx.caller_id() {
                return Err(denied(
                    "OCI stream subscription does not belong to this caller",
                ));
            }
            if previous.id == id {
                return Err(ActrError::InvalidArgument(
                    "OCI stream subscription ID is already registered".into(),
                ));
            }
        }
        let slot = Arc::clone(&self.subscription_slots)
            .try_acquire_owned()
            .map_err(|_| ActrError::Unavailable("OCI stream registration limit reached".into()))?;
        if state.subscriptions.contains_key(&stream_id) {
            self.retire(&mut state, &stream_id)?;
        }
        let streams = Arc::downgrade(self);
        registry.register_for_peer(
            stream_id.clone(),
            Arc::new(move |chunk, sender| {
                let streams = streams.clone();
                Box::pin(async move {
                    let streams = streams.upgrade().ok_or_else(disconnected)?;
                    streams.deliver(id, chunk, sender).await
                })
            }),
            &peer,
        )?;
        state.subscriptions.insert(
            stream_id,
            Subscription {
                registry,
                peer,
                owner: ctx.caller_id().cloned(),
                id,
                slot,
            },
        );
        Ok(())
    }

    pub(super) fn unregister(
        &self,
        ctx: &RuntimeContext,
        request: wire::HostRequest,
        cleanup_only: bool,
    ) -> ActrResult<()> {
        let mut state = self.state.lock().unwrap();
        let Some(subscription) = state.subscriptions.get(&request.stream_id) else {
            return Ok(());
        };
        let caller = ctx.caller_id();
        if subscription.id != request.subscription
            || ((cleanup_only || caller.is_some()) && caller != subscription.owner.as_ref())
        {
            return Err(denied(
                "OCI stream subscription does not belong to this caller",
            ));
        }
        self.retire(&mut state, &request.stream_id)
    }

    fn retire(&self, state: &mut State, stream_id: &str) -> ActrResult<()> {
        let subscription = state
            .subscriptions
            .get(stream_id)
            .expect("checked subscription");
        let drained = subscription
            .registry
            .unregister_for_peer(stream_id, &subscription.peer)?;
        let Subscription { id, slot, .. } = state
            .subscriptions
            .remove(stream_id)
            .expect("checked subscription");
        let writer = self.writer.clone();
        let disconnect = self.disconnect.clone();
        let closed = wire::StreamClosed {
            stream_id: stream_id.into(),
            subscription: id,
        };
        tokio::spawn(async move {
            // Keep the registration charged to the session until the Guest
            // can release the old callback. Never wait in the invocation loop.
            let _slot = slot;
            let notify_closed = async {
                drained.await;
                let frame = writer.frame(id, wire::Body::StreamClosed(closed));
                let (written, receipt) = oneshot::channel();
                let outbound = Outbound {
                    frame,
                    complete: written,
                    stream_access: None,
                };
                if writer.queue.send(outbound).await.is_ok() {
                    let _ = receipt.await;
                }
            };
            tokio::select! {
                _ = disconnect.cancelled() => {}
                _ = notify_closed => {}
            }
        });
        Ok(())
    }

    pub(super) async fn send(
        &self,
        ctx: &RuntimeContext,
        request: wire::HostRequest,
        scope: &RequestScope,
    ) -> ActrResult<()> {
        let target = request
            .target
            .ok_or_else(|| denied("missing OCI stream peer"))?;
        if !self.permissions.can_send(&target, ctx.self_id()) {
            return Err(denied("OCI stream peer is not authorized for sending"));
        }
        let chunk = DataChunk::decode(request.payload.as_slice())
            .map_err(|error| ActrError::DecodeFailure(error.to_string()))?;
        let lane = PayloadType::try_from(request.payload_type)
            .ok()
            .filter(|lane| {
                matches!(
                    lane,
                    PayloadType::StreamReliable | PayloadType::StreamLatencyFirst
                )
            })
            .ok_or_else(|| ActrError::InvalidArgument("invalid OCI DataStream lane".into()))?;
        if !wire::valid_stream_id(&chunk.stream_id)
            || request.payload.len() > wire::MAX_STREAM_CHUNK_BYTES
            || transport_control::barrier_nonce(&chunk).is_some()
        {
            return Err(ActrError::InvalidArgument(
                "invalid OCI DataStream chunk".into(),
            ));
        }
        ctx.send_data_chunk_scoped(&Dest::Peer(target), chunk, lane, Some(scope))
            .await
    }

    async fn deliver(&self, subscription: u64, chunk: DataChunk, sender: ActrId) -> ActrResult<()> {
        if chunk.encoded_len() > wire::MAX_STREAM_CHUNK_BYTES {
            return Err(ActrError::InvalidArgument(
                "OCI DataStream chunk exceeds the IPC limit".into(),
            ));
        }
        let _slot = self.slots.acquire().await.map_err(|_| disconnected())?;
        let (sequence, written, response) = {
            let mut state = self.state.lock().unwrap();
            // The registry captured this exact callback when it accepted
            // the chunk. It may still be draining after unregistration.
            if state.closed {
                return Err(disconnected());
            }
            let sequence = state.sequence.checked_add(1).ok_or_else(disconnected)?;
            state.sequence = sequence;
            let frame = self.writer.frame(
                sequence,
                wire::Body::StreamDelivery(wire::StreamDelivery {
                    subscription,
                    sender: Some(sender),
                    chunk: Some(chunk),
                }),
            );
            let (reply, response) = oneshot::channel();
            let written = self.writer.enqueue(frame)?;
            state.pending.insert(sequence, reply);
            (sequence, written, response)
        };
        let _pending = PendingDelivery {
            streams: self,
            sequence,
        };
        match crate::timer::timeout(
            crate::timer::ids::OCI_STREAM_CALLBACK,
            CALLBACK_TIMEOUT,
            async {
                written.await.map_err(|_| disconnected())?;
                response
                    .await
                    .map_err(|_| disconnected())?
                    .into_actr_result()
                    .map(drop)
            },
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                // A stalled callback may still be running in the Guest. Close the
                // session so it cannot keep servicing RPCs with broken streams.
                self.disconnect.cancel();
                Err(ActrError::TimedOut)
            }
        }
    }

    pub(super) fn complete(&self, sequence: u64, result: wire::OperationResult) {
        if let Some(reply) = self.state.lock().unwrap().pending.remove(&sequence) {
            let _ = reply.send(result);
        }
    }

    pub(super) fn close(&self) {
        self.disconnect.cancel();
        let subscriptions = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            self.slots.close();
            state.pending.clear();
            std::mem::take(&mut state.subscriptions)
        };
        for (id, subscription) in subscriptions {
            let _ = subscription.unregister(&id);
        }
    }
}

fn disconnected() -> ActrError {
    ActrError::Unavailable("OCI stream IPC is closed".into())
}

fn denied(reason: &str) -> ActrError {
    ActrError::PermissionDenied(reason.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn retired_subscription_delivers_already_queued_chunks() {
        let (queue, mut frames) = mpsc::channel(1);
        let streams = Arc::new(Streams::new(
            Writer {
                token: vec![0; wire::SESSION_BYTES],
                queue,
            },
            StreamPermissions::default(),
            CancellationToken::new(),
        ));
        let peer = ActrId::default();
        let registry = Arc::new(DataChunkRegistry::new());
        let callback_streams = Arc::downgrade(&streams);
        registry
            .register_for_peer(
                "reply".into(),
                Arc::new(move |chunk, sender| {
                    let streams = callback_streams.upgrade().unwrap();
                    Box::pin(async move { streams.deliver(1, chunk, sender).await })
                }),
                &peer,
            )
            .unwrap();
        streams.state.lock().unwrap().subscriptions.insert(
            "reply".into(),
            Subscription {
                registry: Arc::clone(&registry),
                peer: peer.clone(),
                owner: None,
                id: 1,
                slot: Arc::clone(&streams.subscription_slots)
                    .try_acquire_owned()
                    .unwrap(),
            },
        );
        for sequence in [1, 2] {
            let chunk = DataChunk {
                stream_id: "reply".into(),
                sequence,
                ..Default::default()
            };
            registry
                .dispatch(chunk, peer.clone(), PayloadType::StreamReliable)
                .await;
        }

        let Outbound {
            frame: first,
            complete: written,
            ..
        } = frames.recv().await.unwrap();
        written.send(()).unwrap();
        streams
            .retire(&mut streams.state.lock().unwrap(), "reply")
            .unwrap();
        streams.complete(first.sequence, Ok(Vec::new()).into());

        let Outbound {
            frame: second,
            complete: written,
            ..
        } = frames.recv().await.unwrap();
        let Some(wire::Body::StreamDelivery(delivery)) = second.body else {
            panic!("stream closed before its second delivery");
        };
        assert_eq!(delivery.chunk.unwrap().sequence, 2);
        written.send(()).unwrap();
        streams.complete(second.sequence, Ok(Vec::new()).into());

        let Outbound {
            frame: closed,
            complete: written,
            ..
        } = frames.recv().await.unwrap();
        let Some(wire::Body::StreamClosed(closed)) = closed.body else {
            panic!("missing stream close notification");
        };
        assert_eq!(closed.subscription, 1);
        written.send(()).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn callback_timeout_disconnects_the_session() {
        let (queue, mut frames) = mpsc::channel(1);
        let disconnect = CancellationToken::new();
        let streams = Streams::new(
            Writer {
                token: vec![0; wire::SESSION_BYTES],
                queue,
            },
            StreamPermissions::default(),
            disconnect.clone(),
        );
        let peer = ActrId::default();

        let chunk = DataChunk {
            stream_id: "reply".into(),
            ..Default::default()
        };
        let (result, ()) = tokio::join!(streams.deliver(1, chunk, peer), async {
            let Outbound {
                frame,
                complete: written,
                ..
            } = frames.recv().await.unwrap();
            assert!(matches!(frame.body, Some(wire::Body::StreamDelivery(_))));
            written.send(()).unwrap();
        });

        assert!(matches!(result, Err(ActrError::TimedOut)));
        assert!(disconnect.is_cancelled());
    }
}
