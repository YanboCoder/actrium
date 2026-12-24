//! Outbound peer relay adapter. Business identities and rotating credentials
//! are mapped here, outside the application-independent relay crates.

use super::websocket::{WebSocketConnection, WebSocketGate};
use crate::timer;
use crate::{
    lifecycle::session_state::SessionState,
    transport::{
        ConnType, DataLane, DeliveryProgress, NetworkError, NetworkResult, PeerTransport,
        SecureCell, SecureChannelState, SendAttemptResult, VerifiedPeerContext, WireHandle,
        WireIdentity, secure_channel::RpcPin,
    },
};
use actr_protocol::{ActrId, ActrType, PayloadType, prost::Message as ProstMessage};
use actr_relay_security::{
    ActrChannelEnrollment, ActrChannelIdentity, ActrChannelSession, IdentityKey, IdentityRequest,
    IssuedIdentity, IssuerKey, LocalIdentity, SecureSession, VerifiedActrChannel, signing_key_id,
};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use loran_relay_protocol::{
    ClientControl, MAX_CONTROL_BYTES, RelayDiscovery, SUBPROTOCOL, ServerControl, decode_data,
    encode_data,
};
use sha2::Digest as _;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    sync::{
        Arc, OnceLock, RwLock as SyncRwLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, RwLock, Semaphore, mpsc, oneshot, watch};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Error as WsError, Message, client::IntoClientRequest, protocol::WebSocketConfig,
    },
};
use tokio_util::sync::CancellationToken;

const MAX_FRAME: usize = 8 * 1024 * 1024 + 64;
const QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// Transport-wide receive byte budget shared across all peers on this Relay socket.
const SHARED_RECEIVE_BUDGET_BYTES: usize = QUEUE_BYTES;
/// Per-peer receive byte budget: large enough for a single max-size fragmented
/// application message (`actr_relay_security::MAX_APPLICATION_BYTES`) or a 7 MiB
/// reliable stream burst, while strictly smaller than `SHARED_RECEIVE_BUDGET_BYTES`
/// so a single noisy peer cannot exhaust the shared transport budget.
const PEER_RECEIVE_BUDGET_BYTES: usize = 9 * 1024 * 1024;
/// Minimum receive-budget reservation per encrypted record so bursts of tiny
/// frames still have a finite count bound.
const MIN_RECEIVE_RECORD_BYTES: usize = 1024;
/// Slot bound on each peer's virtual incoming queue, matching the maximum
/// number of records permitted by `PEER_RECEIVE_BUDGET_BYTES` at
/// `MIN_RECEIVE_RECORD_BYTES`.
const PEER_RECEIVE_QUEUE_SLOTS: usize = PEER_RECEIVE_BUDGET_BYTES / MIN_RECEIVE_RECORD_BYTES;
const OUTGOING_QUEUE_SLOTS: usize = 128;
const CLOSE_QUEUE_SLOTS: usize = 512;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DESIRED_PEERS: usize = 1024;

static RUNTIME_INSTANCE_ID: OnceLock<String> = OnceLock::new();

pub(crate) fn runtime_instance_id() -> &'static str {
    RUNTIME_INSTANCE_ID
        .get_or_init(|| uuid::Uuid::new_v4().to_string())
        .as_str()
}

fn bind_runtime_instance_id_to(
    slot: &OnceLock<String>,
    id: uuid::Uuid,
) -> actr_protocol::ActrResult<()> {
    if id.is_nil() {
        return Err(actr_protocol::ActrError::InvalidArgument(
            "runtime instance ID must not be nil".into(),
        ));
    }
    slot.set(id.to_string()).map_err(|_| {
        actr_protocol::ActrError::InvalidArgument("runtime instance ID is already set".into())
    })
}

pub(crate) fn bind_runtime_instance_id(id: uuid::Uuid) -> actr_protocol::ActrResult<()> {
    bind_runtime_instance_id_to(&RUNTIME_INSTANCE_ID, id)
}

fn closed() -> NetworkError {
    NetworkError::WebSocketClosed("Relay channel closed".into())
}
fn ws_closed() -> WsError {
    WsError::ConnectionClosed
}
fn receive_record_reservation(payload_len: usize) -> NetworkResult<u32> {
    u32::try_from(payload_len.max(MIN_RECEIVE_RECORD_BYTES)).map_err(|_| {
        NetworkError::ConnectionError("Relay receive record exceeds budget size".into())
    })
}

struct Outgoing {
    message: Message,
    ack: Option<oneshot::Sender<Result<(), WsError>>>,
    pin: Option<QueuedPin>,
    _permit: Option<OwnedSemaphorePermit>,
    _slot: OwnedSemaphorePermit,
    _close: Option<CloseTicket>,
}

/// State belonging to one physical relay channel, including its retirement.
#[derive(Debug)]
struct RelayChannelLive {
    current: AtomicBool,
    write_gate: SyncRwLock<()>,
    secure: SecureCell,
    cancel: CancellationToken,
}

impl RelayChannelLive {
    fn is_current(&self, context: &VerifiedPeerContext) -> bool {
        self.current.load(Ordering::Acquire)
            && !self.cancel.is_cancelled()
            && self.secure.verified_peer().as_deref() == Some(context)
    }

    fn retire(&self) {
        let _guard = self.write_gate.write().unwrap_or_else(|p| p.into_inner());
        self.current.store(false, Ordering::Release);
        self.cancel.cancel();
        self.secure.drive_terminal(SecureChannelState::Failed);
    }
}

#[derive(Clone, Debug)]
struct QueuedPin {
    pin: RpcPin,
    live: Arc<RelayChannelLive>,
    cancel: CancellationToken,
}

impl QueuedPin {
    fn check(&self) -> NetworkResult<()> {
        if self.cancel.is_cancelled() || !self.live.is_current(&self.pin.channel) {
            return Err(NetworkError::SecureChannelNotReady(
                "Relay channel was retired".into(),
            ));
        }
        self.pin.check(self.live.secure.verified_peer())
    }
}

/// A failed or cancelled encryption must retire the channel because Noise's
/// outbound nonce may already have advanced even when no record was submitted.
struct PinnedAttemptGuard {
    live: Arc<RelayChannelLive>,
    cancel: CancellationToken,
    encrypted: bool,
    completed: bool,
}

impl Drop for PinnedAttemptGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        if self.encrypted && !self.completed {
            self.live.retire();
        }
    }
}

/// Return true when the physical socket must be discarded.
async fn write_outgoing<S>(sink: &mut S, queued: Outgoing) -> bool
where
    S: futures_util::Sink<Message, Error = WsError> + Unpin,
{
    let Outgoing {
        message,
        ack,
        pin,
        _permit,
        _slot,
        _close,
    } = queued;
    if let Some(pin) = &pin
        && pin.check().is_err()
    {
        pin.live.retire();
        if let Some(ack) = ack {
            let _ = ack.send(Err(ws_closed()));
        }
        return false;
    }

    let (result, socket_corrupted) = if let Some(pin) = &pin {
        let epoch = pin.live.secure.epoch();
        let remaining = pin.pin.not_after_ms.saturating_sub(now_millis());
        let deadline = IO_TIMEOUT.min(Duration::from_millis(remaining));
        let write = sink.send(message);
        tokio::pin!(write);
        let write_polled = AtomicBool::new(false);
        // Serialize each actual socket poll with replacement of this channel.
        // Recheck the pin on every poll, including wakeups.
        let guarded_write = std::future::poll_fn(|cx| {
            let _guard = pin
                .live
                .write_gate
                .read()
                .unwrap_or_else(|p| p.into_inner());
            let _transition = pin.live.secure.write_guard();
            if pin.check().is_err() {
                return std::task::Poll::Ready(Err(ws_closed()));
            }
            write_polled.store(true, Ordering::Release);
            write.as_mut().poll(cx)
        });
        let result = tokio::select! {
            biased;
            _ = pin.cancel.cancelled() => Err(ws_closed()),
            _ = pin.live.cancel.cancelled() => Err(ws_closed()),
            _ = pin.live.secure.wait_after(epoch) => Err(ws_closed()),
            result = timer::timeout(timer::ids::RELAY_SOCKET_WRITE, deadline, guarded_write) => {
                result.unwrap_or_else(|_| Err(ws_closed()))
            },
        };
        let socket_corrupted = match &result {
            Ok(()) => false,
            Err(_) => write_polled.load(Ordering::Acquire),
        };
        (result, socket_corrupted)
    } else {
        let result = timer::timeout(
            timer::ids::RELAY_SOCKET_WRITE,
            IO_TIMEOUT,
            sink.send(message),
        )
        .await
        .unwrap_or_else(|_| Err(ws_closed()));
        let socket_corrupted = result.is_err();
        (result, socket_corrupted)
    };
    let result = if let Some(pin) = &pin {
        if result.is_err() || pin.check().is_err() {
            pin.live.retire();
            Err(ws_closed())
        } else {
            result
        }
    } else {
        result
    };
    if let Some(ack) = ack {
        let _ = ack.send(result);
    }
    socket_corrupted
}

struct CloseTicket {
    channel: u64,
    pending: Arc<std::sync::Mutex<HashSet<u64>>>,
}

impl Drop for CloseTicket {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.channel);
    }
}

#[derive(Clone)]
struct Transport {
    tx: mpsc::Sender<Outgoing>,
    budget: Arc<Semaphore>,
    outgoing_slots: Arc<Semaphore>,
    close_slots: Arc<Semaphore>,
    pending_closes: Arc<std::sync::Mutex<HashSet<u64>>>,
    encryption_budget: Arc<Semaphore>,
    cancel: CancellationToken,
    actr_identity: Arc<ActrChannelIdentity>,
}

impl Transport {
    async fn submit(&self, message: Message) -> Result<(), WsError> {
        self.submit_inner(message, None).await
    }

    async fn submit_inner(&self, message: Message, pin: Option<QueuedPin>) -> Result<(), WsError> {
        let size = message.len().max(1);
        if size > MAX_FRAME {
            return Err(WsError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "relay message too large",
            )));
        }
        let send = async {
            let permit = self
                .budget
                .clone()
                .acquire_many_owned(size as u32)
                .await
                .map_err(|_| ws_closed())?;
            let slot = self
                .outgoing_slots
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ws_closed())?;
            if pin.as_ref().is_some_and(|pin| pin.check().is_err()) {
                return Err(ws_closed());
            }
            let (tx, rx) = oneshot::channel();
            self.tx
                .send(Outgoing {
                    message,
                    ack: Some(tx),
                    pin,
                    _permit: Some(permit),
                    _slot: slot,
                    _close: None,
                })
                .await
                .map_err(|_| ws_closed())?;
            rx.await.map_err(|_| ws_closed())?
        };
        tokio::select! {
            _ = self.cancel.cancelled() => Err(ws_closed()),
            result = timer::timeout(timer::ids::RELAY_SUBMIT, IO_TIMEOUT, send) => result.unwrap_or_else(|_| Err(ws_closed())),
        }
    }

    async fn control(&self, control: ClientControl) -> NetworkResult<()> {
        self.submit(Message::Text(
            serde_json::to_string(&control)
                .expect("serializable relay control")
                .into(),
        ))
        .await
        .map_err(NetworkError::from)
    }

    fn try_close(&self, channel: u64) {
        if self.cancel.is_cancelled() {
            return;
        }
        if !self.pending_closes.lock().unwrap().insert(channel) {
            return;
        }
        let ticket = CloseTicket {
            channel,
            pending: self.pending_closes.clone(),
        };
        // Close controls have their own queue and byte reservation. A peer
        // exhausting the data budget must not tear down the shared socket.
        let Ok(slot) = self.close_slots.clone().try_acquire_owned() else {
            tracing::warn!(channel, "Relay close queue is full");
            return;
        };
        let message = serde_json::to_string(&ClientControl::Close { channel }).unwrap();
        if self
            .tx
            .try_send(Outgoing {
                message: Message::Text(message.into()),
                ack: None,
                pin: None,
                _permit: None,
                _slot: slot,
                _close: Some(ticket),
            })
            .is_err()
        {
            tracing::debug!(
                channel,
                "Relay writer is no longer accepting close controls"
            );
        }
    }
}

#[derive(Clone)]
enum Status {
    Discovering,
    Disabled,
    Reconnecting,
    Ready(Transport),
}

struct BudgetedPayload {
    payload: Bytes,
    _permits: Vec<OwnedSemaphorePermit>,
}
impl AsRef<[u8]> for BudgetedPayload {
    fn as_ref(&self) -> &[u8] {
        &self.payload
    }
}
struct PendingRequest {
    peer: ActrId,
    reply: oneshot::Sender<NetworkResult<(u64, WebSocketConnection)>>,
}
type PendingMap = Arc<std::sync::Mutex<HashMap<u64, PendingRequest>>>;
struct PendingGuard {
    pending: PendingMap,
    request: u64,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.request);
    }
}
struct Channel {
    security: Arc<Mutex<SecureSession>>,
    transport: Transport,
    live: Arc<RelayChannelLive>,
    receive_budget: Arc<Semaphore>,
    receive_permits: Mutex<Vec<OwnedSemaphorePermit>>,
    connected: AtomicBool,
    local: ActrId,
    pending_request: Mutex<Option<u64>>,
    created: tokio::time::Instant,
    peer: ActrId,
    conn: WebSocketConnection,
    tx: mpsc::Sender<Message>,
    ready: watch::Sender<bool>,
    cancel: CancellationToken,
}

struct SinkState {
    transport: Transport,
    channel: u64,
    ready: watch::Receiver<bool>,
    security: Arc<Mutex<SecureSession>>,
    cancel: CancellationToken,
    write_cancel: CancellationToken,
}
impl Drop for SinkState {
    fn drop(&mut self) {
        if !self.cancel.is_cancelled() {
            self.transport.try_close(self.channel);
            self.cancel.cancel();
        }
    }
}

/// Sends pinned traffic through one captured relay channel and physical socket.
pub(super) struct RelayPinnedSender {
    channel: u64,
    transport: Transport,
    security: Arc<Mutex<SecureSession>>,
    sink: crate::transport::WsSink,
    live: Arc<RelayChannelLive>,
    ready: watch::Receiver<bool>,
}

impl RelayPinnedSender {
    fn new(channel: u64, entry: &Channel) -> Self {
        Self {
            channel,
            transport: entry.transport.clone(),
            security: entry.security.clone(),
            sink: entry.conn.sink(),
            live: entry.live.clone(),
            ready: entry.ready.subscribe(),
        }
    }

    pub(super) fn can_register(&self, context: &VerifiedPeerContext) -> bool {
        context.transport_kind == "relay"
            && context.channel_id == self.channel.to_string()
            && self.live.is_current(context)
    }

    pub(super) fn verified_channel_is_current(&self, context: &VerifiedPeerContext) -> bool {
        *self.ready.borrow() && self.can_register(context)
    }

    pub(super) async fn send_pinned(
        &self,
        payload_type: PayloadType,
        data: Bytes,
        pin: &RpcPin,
    ) -> SendAttemptResult {
        let queued = QueuedPin {
            pin: pin.clone(),
            live: self.live.clone(),
            cancel: CancellationToken::new(),
        };
        let mut attempt = PinnedAttemptGuard {
            live: self.live.clone(),
            cancel: queued.cancel.clone(),
            encrypted: false,
            completed: false,
        };
        let expiry_ms = pin.not_after_ms.min(
            pin.channel
                .peer_credential_expires_at_epoch_secs
                .saturating_mul(1000),
        );
        // Keep even an unexpectedly distant timestamp representable by the
        // platform monotonic clock. This cap can only shorten authorization.
        let expiry_wait =
            Duration::from_millis(expiry_ms.saturating_sub(now_millis()).min(86_400_000));
        let epoch = self.live.secure.epoch();
        let send = async {
            if !self.verified_channel_is_current(&pin.channel) {
                return Err(NetworkError::SecureChannelNotReady(
                    "Relay channel no longer matches the pinned session".into(),
                ));
            }
            queued.check()?;
            if payload_type == PayloadType::MediaRtp {
                return Err(NetworkError::InvalidArgument(
                    "Native media requires WebRTC".into(),
                ));
            }
            let len = u32::try_from(data.len()).map_err(|_| {
                NetworkError::InvalidArgument("Relay payload exceeds size limit".into())
            })?;
            let frame_len = data.len().checked_add(5).ok_or_else(|| {
                NetworkError::InvalidArgument("Relay payload exceeds size limit".into())
            })?;
            let bytes = actr_relay_security::encrypted_bytes(frame_len).map_err(secure_error)?;
            let mut frame = Vec::with_capacity(frame_len);
            frame.push(payload_type as u8);
            frame.extend_from_slice(&len.to_be_bytes());
            frame.extend_from_slice(&data);

            // All lanes and direct responses use this same physical sink lock,
            // so record ordering remains identical to the ordinary Noise path.
            let sink = self.sink.lock().await;
            if sink.is_none() {
                return Err(closed());
            }
            queued.check()?;
            let encrypted = timer::timeout(
                timer::ids::RELAY_SUBMIT,
                IO_TIMEOUT,
                self.transport
                    .encryption_budget
                    .clone()
                    .acquire_many_owned(bytes as u32),
            )
            .await
            .map_err(|_| closed())?
            .map_err(|_| closed())?;
            queued.check()?;
            let mut security = self.security.lock().await;
            let verified = security.verified_actr().cloned().ok_or_else(closed)?;
            let current = verified_peer_context(
                pin.channel.local_actr_id.clone(),
                pin.channel.peer_actr_id.clone(),
                &pin.channel.channel_id,
                pin.channel.channel_generation,
                verified,
            )?;
            if current != *pin.channel {
                return Err(NetworkError::SecureChannelNotReady(
                    "Noise session no longer matches the pinned context".into(),
                ));
            }
            let records = {
                let _guard = self
                    .live
                    .write_gate
                    .read()
                    .unwrap_or_else(|p| p.into_inner());
                queued.check()?;
                attempt.encrypted = true;
                security.send(&frame, now_secs()).map_err(secure_error)?
            };
            drop(security);
            for record in records {
                queued.check()?;
                let encoded = encode_data(self.channel, &record).map_err(|_| closed())?;
                self.transport
                    .submit_inner(Message::Binary(encoded), Some(queued.clone()))
                    .await
                    .map_err(|_| closed())?;
            }
            queued.check()?;
            drop(encrypted);
            drop(sink);
            Ok(())
        };
        let result = tokio::select! {
            biased;
            _ = self.live.cancel.cancelled() => Err(closed()),
            _ = self.live.secure.wait_after(epoch) => Err(NetworkError::SecureChannelNotReady(
                "Relay channel changed during pinned send".into(),
            )),
            _ = timer::sleep(timer::ids::RELAY_PIN_EXPIRY, expiry_wait) => Err(
                NetworkError::CredentialExpired("Pinned relay authorization expired".into()),
            ),
            result = send => result,
        };
        match result {
            Ok(()) => {
                attempt.completed = true;
                SendAttemptResult::submitted()
            }
            Err(error) if attempt.encrypted => {
                let error = if matches!(error, NetworkError::SecureChannelNotReady(_)) {
                    NetworkError::ChannelClosed(error.to_string())
                } else {
                    error
                };
                SendAttemptResult::failed(error, DeliveryProgress::Unknown)
            }
            Err(error) => SendAttemptResult::failed_pre_send(error),
        }
    }
}

struct RelayPinnedLane {
    inner: Arc<dyn DataLane>,
    sender: RelayPinnedSender,
    channel: Arc<VerifiedPeerContext>,
    payload_type: PayloadType,
}

impl std::fmt::Debug for RelayPinnedLane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayPinnedLane")
            .field("payload_type", &self.payload_type)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl DataLane for RelayPinnedLane {
    async fn send_pinned_with_progress(
        &self,
        data: Bytes,
        channel: &VerifiedPeerContext,
        not_after_ms: u64,
    ) -> SendAttemptResult {
        if self.channel.as_ref() != channel {
            return SendAttemptResult::failed_pre_send(NetworkError::SecureChannelNotReady(
                "Pinned relay lane does not match the requested channel".into(),
            ));
        }
        let pin = RpcPin {
            channel: self.channel.clone(),
            not_after_ms,
        };
        self.sender.send_pinned(self.payload_type, data, &pin).await
    }

    async fn recv(&self) -> NetworkResult<Bytes> {
        self.inner.recv().await
    }

    async fn try_recv(&self) -> NetworkResult<Option<Bytes>> {
        self.inner.try_recv().await
    }

    fn lane_type(&self) -> &'static str {
        "RelayPinned"
    }

    fn is_healthy(&self) -> bool {
        self.sender.verified_channel_is_current(&self.channel) && self.inner.is_healthy()
    }
}

/// One WSS per node, shared by all peers. Only a peer-acknowledged channel is
/// exposed to WirePool; opening the relay socket alone is insufficient.
pub(crate) struct RelayClient {
    signaling_url: String,
    ais_endpoint: String,
    client_key: Option<crate::issuer_client::RealmClientKey>,
    issuers: RwLock<HashMap<u32, IssuerKey>>,
    local_identity: RwLock<Option<Arc<LocalIdentity>>>,
    actr_identity: RwLock<Option<Arc<ActrChannelIdentity>>>,
    actr_storage_root: Option<std::path::PathBuf>,
    actr_key_namespace: Option<String>,
    reissue: Option<crate::lifecycle::credential_manager::CredentialManager>,
    membership: OnceLock<crate::lifecycle::membership::MembershipHandle>,
    enrollment: Mutex<()>,
    /// Credential digests already tried against the Actr-key-binding heal,
    /// so a persistent enrollment rejection cannot rotate credentials in a
    /// loop.
    heal_attempted: std::sync::Mutex<HashSet<[u8; 32]>>,
    runtime_instance_id: String,
    session: SessionState,
    gate: Arc<WebSocketGate>,
    shutdown: CancellationToken,
    status: watch::Sender<Status>,
    retry_disabled: Notify,
    channels: RwLock<HashMap<u64, Arc<Channel>>>,
    peers: RwLock<HashMap<ActrId, u64>>,
    active_channels: std::sync::Mutex<HashMap<ActrId, Weak<RelayChannelLive>>>,
    pending: PendingMap,
    desired: Mutex<VecDeque<ActrId>>,
    transport_manager: OnceLock<Weak<PeerTransport>>,
    next_wire: AtomicU64,
    peer_locks: Mutex<HashMap<ActrId, Weak<Mutex<()>>>>,
    next_request: AtomicU64,
}

impl RelayClient {
    #[allow(clippy::too_many_arguments)] // One required setting per transport concern.
    pub(crate) fn new(
        signaling_url: String,
        ais_endpoint: String,
        client_key: Option<crate::issuer_client::RealmClientKey>,
        session: SessionState,
        gate: Arc<WebSocketGate>,
        shutdown: CancellationToken,
        actr_storage_root: Option<std::path::PathBuf>,
        actr_key_namespace: Option<String>,
        reissue: Option<crate::lifecycle::credential_manager::CredentialManager>,
    ) -> Arc<Self> {
        super::ensure_tls_provider();
        let (status, _) = watch::channel(Status::Discovering);
        Arc::new(Self {
            signaling_url,
            ais_endpoint,
            client_key,
            issuers: RwLock::new(HashMap::new()),
            local_identity: RwLock::new(None),
            actr_identity: RwLock::new(None),
            actr_storage_root,
            actr_key_namespace,
            reissue,
            membership: OnceLock::new(),
            enrollment: Mutex::new(()),
            heal_attempted: std::sync::Mutex::new(HashSet::new()),
            runtime_instance_id: runtime_instance_id().to_owned(),
            session,
            gate,
            shutdown,
            status,
            retry_disabled: Notify::new(),
            channels: RwLock::new(HashMap::new()),
            peers: RwLock::new(HashMap::new()),
            active_channels: std::sync::Mutex::new(HashMap::new()),
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            desired: Mutex::new(VecDeque::new()),
            transport_manager: OnceLock::new(),
            next_wire: AtomicU64::new(1),
            peer_locks: Mutex::new(HashMap::new()),
            next_request: AtomicU64::new(1),
        })
    }

    pub(crate) fn start(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let client = self.clone();
        tokio::spawn(async move {
            client.run().await;
        })
    }

    pub(crate) fn set_transport(&self, transport: &Arc<PeerTransport>) {
        let _ = self.transport_manager.set(Arc::downgrade(transport));
    }

    pub(crate) fn install_membership(
        &self,
        handle: crate::lifecycle::membership::MembershipHandle,
    ) {
        let _ = self.membership.set(handle);
    }

    pub(crate) fn wire(self: &Arc<Self>, peer: ActrId) -> Arc<dyn WireHandle> {
        let generation = self.next_wire.fetch_add(1, Ordering::Relaxed);
        Arc::new(RelayWire {
            client: self.clone(),
            peer,
            generation,
            connection: SyncRwLock::new(None),
        })
    }

    pub(crate) async fn existing_wire(
        self: &Arc<Self>,
        peer: &ActrId,
    ) -> Option<Arc<dyn WireHandle>> {
        let id = self.peers.read().await.get(peer).copied()?;
        let entry = self.channels.read().await.get(&id).cloned()?;
        if entry.cancel.is_cancelled() || !*entry.ready.borrow() {
            return None;
        }
        Some(Arc::new(RelayWire {
            client: self.clone(),
            peer: peer.clone(),
            generation: self.next_wire.fetch_add(1, Ordering::Relaxed),
            connection: SyncRwLock::new(Some(entry.conn.clone())),
        }))
    }

    async fn warm(self: Arc<Self>, cancel: CancellationToken) {
        loop {
            let peers: Vec<_> = self.desired.lock().await.iter().cloned().collect();
            let connections = futures_util::stream::iter(peers)
                .map(|peer| {
                    let client = self.clone();
                    async move {
                        let _ = client.connect_desired_peer(peer).await;
                    }
                })
                .buffer_unordered(16)
                .collect::<Vec<_>>();
            tokio::select! { _ = cancel.cancelled() => return, _ = connections => {} }
            tokio::select! { _ = cancel.cancelled() => return, _ = timer::sleep(timer::ids::RELAY_WARM_RECONNECT, Duration::from_secs(5)) => {} }
        }
    }

    #[tracing::instrument(name = "relay.discover", skip_all)]
    async fn discover(&self) -> NetworkResult<Option<String>> {
        let mut url = url::Url::parse(&self.signaling_url)
            .map_err(|_| NetworkError::InvalidArgument("Invalid signaling URL".into()))?;
        if !matches!(url.scheme(), "ws" | "wss") {
            return Err(NetworkError::InvalidArgument(
                "Invalid signaling scheme".into(),
            ));
        }
        let secure = url.scheme() == "wss";
        url.set_scheme(if secure { "https" } else { "http" })
            .map_err(|_| NetworkError::InvalidArgument("Invalid signaling scheme".into()))?;
        url.set_path("/relay/config");
        url.set_query(None);
        url.set_fragment(None);
        let client = reqwest::Client::builder()
            .timeout(IO_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| NetworkError::ConnectionError(error.to_string()))?;
        let mut response = crate::wire::webrtc::trace::inject_span_context_to_reqwest(
            &tracing::Span::current(),
            client.get(url.clone()),
        )
        .send()
        .await
        .map_err(|error| NetworkError::ConnectionError(error.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(NetworkError::ConnectionError(
                "Relay discovery failed".into(),
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| NetworkError::ConnectionError(error.to_string()))?
        {
            if body.len() + chunk.len() > MAX_CONTROL_BYTES {
                return Err(NetworkError::InvalidArgument(
                    "Relay discovery exceeds size limit".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let discovery: RelayDiscovery = serde_json::from_slice(&body)
            .map_err(|error| NetworkError::DeserializationError(error.to_string()))?;
        if discovery.version != 1 {
            return Err(NetworkError::InvalidArgument(
                "Unsupported relay discovery version".into(),
            ));
        }
        if !discovery.enabled && discovery.url.is_none() {
            return Ok(None);
        }
        let endpoint = if let Some(endpoint) = discovery.url {
            endpoint
        } else {
            url.set_scheme(if secure { "wss" } else { "ws" }).unwrap();
            url.set_path("/relay/ws");
            url.to_string()
        };
        let parsed = url::Url::parse(&endpoint)
            .map_err(|_| NetworkError::InvalidArgument("Invalid advertised relay URL".into()))?;
        if !matches!(parsed.scheme(), "ws" | "wss")
            || (secure && parsed.scheme() != "wss")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(NetworkError::InvalidArgument(
                "Invalid or insecure advertised relay URL".into(),
            ));
        }
        Ok(Some(endpoint))
    }

    async fn run(self: Arc<Self>) {
        let mut backoff_ms = 250u64;
        let mut readiness = self.session.subscribe_readiness();
        loop {
            if self.shutdown.is_cancelled() {
                break;
            }
            readiness.borrow_and_update();
            if self.session.phase().await
                == crate::lifecycle::session_state::SessionPhase::RealmUnavailable
            {
                self.status.send_replace(Status::Disabled);
                self.clear().await;
                tokio::select! {
                    _ = self.shutdown.cancelled() => break,
                    changed = readiness.changed() => if changed.is_err() { break; },
                }
                continue;
            }
            let started = tokio::time::Instant::now();
            let attempt = async {
                match self.discover().await {
                    Ok(Some(url)) => self.run_connection(url).await,
                    Ok(None) => {
                        self.status.send_replace(Status::Disabled);
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            };
            let result = tokio::select! { _ = self.shutdown.cancelled() => break, result = attempt => result };
            if self.session.phase().await
                == crate::lifecycle::session_state::SessionPhase::RealmUnavailable
            {
                self.status.send_replace(Status::Disabled);
                self.clear().await;
                continue;
            }
            if matches!(*self.status.borrow(), Status::Disabled) {
                self.clear().await;
                let delay = Duration::from_millis(backoff_ms);
                tokio::select! {
                    _ = self.shutdown.cancelled() => break,
                    _ = self.retry_disabled.notified() => {},
                    _ = timer::sleep(timer::ids::RELAY_RECONNECT_BACKOFF, delay) => {},
                }
                self.status.send_replace(Status::Discovering);
                backoff_ms = (backoff_ms * 2).min(30_000);
                continue;
            }
            if started.elapsed() > Duration::from_secs(10) {
                backoff_ms = 250;
            }
            self.status.send_replace(Status::Reconnecting);
            self.clear().await;
            if let Err(error) = result {
                tracing::debug!(error = %error, "Relay reconnect scheduled");
            }
            let delay =
                Duration::from_millis(backoff_ms + rand::random::<u64>() % (backoff_ms / 4 + 1));
            tokio::select! { _ = self.shutdown.cancelled() => break, _ = timer::sleep(timer::ids::RELAY_RECONNECT_BACKOFF, delay) => {} }
            backoff_ms = (backoff_ms * 2).min(30_000);
        }
        self.status.send_replace(Status::Disabled);
        self.clear().await;
    }

    async fn run_connection(self: &Arc<Self>, url: String) -> NetworkResult<()> {
        let snapshot = self.session.snapshot().await;
        let endpoint = snapshot.actr_id.to_string_repr();
        let generation = snapshot.generation;
        let initial_token = snapshot.credential.encode_to_vec();
        let expires_at = snapshot.credential_expires_at.seconds;
        let (socket, identity, actr_identity) = {
            use tracing::Instrument;
            let connect_span = tracing::info_span!("relay.connect", endpoint = %endpoint);
            async {
                let (identity, actr_identity) = self
                    .certified_identity(&endpoint, &snapshot.renewal_token)
                    .await?;
                let mut request = url.into_client_request()?;
                request
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", SUBPROTOCOL.parse().unwrap());
                crate::wire::webrtc::trace::inject_span_context_to_ws_request(
                    &tracing::Span::current(),
                    &mut request,
                );
                let (mut socket, response) = timer::timeout(
                    timer::ids::RELAY_SOCKET_CONNECT,
                    CONNECT_TIMEOUT,
                    connect_async_with_config(
                        request,
                        Some(
                            WebSocketConfig::default()
                                .max_message_size(Some(actr_relay_security::MAX_RECORD_BYTES + 8))
                                .max_frame_size(Some(actr_relay_security::MAX_RECORD_BYTES + 8))
                                .max_write_buffer_size(QUEUE_BYTES),
                        ),
                        true,
                    ),
                )
                .await
                .map_err(|_| closed())??;
                if response
                    .headers()
                    .get("sec-websocket-protocol")
                    .is_none_or(|header| header != SUBPROTOCOL)
                {
                    return Err(NetworkError::ConnectionError(
                        "Relay subprotocol not negotiated".into(),
                    ));
                }
                let hello = ClientControl::Hello {
                    endpoint,
                    token: STANDARD.encode(
                        serde_json::to_vec(&identity.relay_credential()).map_err(|_| closed())?,
                    ),
                };
                timer::timeout(
                    timer::ids::RELAY_AUTHENTICATION,
                    IO_TIMEOUT,
                    socket.send(Message::Text(serde_json::to_string(&hello).unwrap().into())),
                )
                .await
                .map_err(|_| closed())??;
                let welcome =
                    timer::timeout(timer::ids::RELAY_AUTHENTICATION, IO_TIMEOUT, socket.next())
                        .await
                        .map_err(|_| closed())?
                        .ok_or_else(closed)??;
                let Message::Text(text) = welcome else {
                    return Err(closed());
                };
                if !matches!(
                    serde_json::from_str::<ServerControl>(&text),
                    Ok(ServerControl::Welcome { .. })
                ) {
                    return Err(closed());
                }
                Ok::<_, NetworkError>((socket, identity, actr_identity))
            }
            .instrument(connect_span)
            .await?
        };
        let (mut sink, mut stream) = socket.split();
        let (tx, mut rx) = mpsc::channel::<Outgoing>(OUTGOING_QUEUE_SLOTS + CLOSE_QUEUE_SLOTS);
        let cancel = self.shutdown.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let transport = Transport {
            tx,
            budget: Arc::new(Semaphore::new(QUEUE_BYTES)),
            outgoing_slots: Arc::new(Semaphore::new(OUTGOING_QUEUE_SLOTS)),
            close_slots: Arc::new(Semaphore::new(CLOSE_QUEUE_SLOTS)),
            pending_closes: Arc::new(std::sync::Mutex::new(HashSet::new())),
            encryption_budget: Arc::new(Semaphore::new(QUEUE_BYTES)),
            cancel: cancel.clone(),
            actr_identity,
        };
        let writer_cancel = cancel.clone();
        let writer = tokio::spawn(async move {
            let mut discard_socket = false;
            loop {
                tokio::select! {
                    _ = writer_cancel.cancelled() => break,
                    queued = rx.recv() => {
                        let Some(queued) = queued else { break; };
                        if write_outgoing(&mut sink, queued).await {
                            discard_socket = true;
                            break;
                        }
                    }
                }
            }
            writer_cancel.cancel();
            if !discard_socket {
                let _ = timer::timeout(
                    timer::ids::RELAY_SOCKET_SHUTDOWN,
                    Duration::from_secs(1),
                    sink.close(),
                )
                .await;
            }
        });
        self.status.send_replace(Status::Ready(transport.clone()));
        let warm = tokio::spawn(self.clone().warm(cancel.clone()));
        let budget = Arc::new(Semaphore::new(SHARED_RECEIVE_BUDGET_BYTES));
        let mut identity_check =
            timer::interval(timer::ids::RELAY_IDENTITY_POLL, Duration::from_secs(1));
        let result = loop {
            tokio::select! {
                _ = cancel.cancelled() => break Ok(()),
                _ = identity_check.tick() => {
                    let current = self.session.snapshot().await;
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
                    if identity.expires_at.min(transport.actr_identity.expires_at()) <= now_secs() + 30 { break Ok(()); }
                    let expired: Vec<_> = self.channels.read().await.iter().filter_map(|(id, entry)| {
                        let expired = if *entry.ready.borrow() {
                            !entry.conn.secure_cell().is_io_sendable()
                        } else {
                            entry.created.elapsed() > Duration::from_secs(10)
                        };
                        expired.then_some(*id)
                    }).collect();
                    for id in expired { self.close_channel(id).await; transport.try_close(id); }
                    if current.generation != generation || (expires_at.saturating_sub(now) < 30 && current.credential.encode_to_vec() != initial_token) { break Ok(()); }
                }
                message = stream.next() => match message {
                    Some(Ok(Message::Text(text))) if text.len() <= MAX_CONTROL_BYTES => {
                        match serde_json::from_str::<ServerControl>(&text) {
                            Ok(control) => if let Err(error) = self.handle_control(control, &transport).await { break Err(error); },
                            Err(_) => break Err(NetworkError::DeserializationError("Malformed relay control".into())),
                        }
                    }
                    Some(Ok(Message::Binary(frame))) => {
                        let (channel_id, payload) = match decode_data(frame, MAX_FRAME) { Ok(frame) => frame, Err(_) => break Err(closed()) };
                        if let Err(error) = self.receive_secure(channel_id, payload, &transport, &budget).await {
                            tracing::warn!(channel_id, %error, "Relay secure channel rejected");
                            self.close_channel(channel_id).await;
                            transport.try_close(channel_id);
                        }
                    }
                    Some(Ok(Message::Ping(data))) => if transport.submit(Message::Pong(data)).await.is_err() { break Err(closed()); },
                    Some(Ok(Message::Pong(_))) => {},
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break Err(closed()),
                    _ => break Err(NetworkError::DeserializationError("Unexpected relay frame".into())),
                }
            }
        };
        cancel.cancel();
        let _ = writer.await;
        let _ = warm.await;
        result
    }

    async fn install(
        &self,
        channel: u64,
        endpoint: String,
        transport: &Transport,
        actr_front: bool,
    ) -> NetworkResult<Arc<Channel>> {
        if let Some(entry) = self.channels.read().await.get(&channel).cloned() {
            if entry.peer.to_string_repr() != endpoint {
                return Err(NetworkError::DeserializationError(
                    "Relay channel identity changed".into(),
                ));
            }
            return Ok(entry);
        }
        let peer = ActrId::from_string_repr(&endpoint).map_err(|_| {
            NetworkError::DeserializationError("Invalid relay peer identity".into())
        })?;
        if self.channels.read().await.len() >= 256 {
            return Err(NetworkError::ConnectionError(
                "Relay channel capacity exceeded".into(),
            ));
        }
        if peer.to_string_repr() != endpoint || peer.realm != self.session.actr_id().await.realm {
            return Err(NetworkError::DeserializationError(
                "Relay peer identity mismatch".into(),
            ));
        }
        let identity = &transport.actr_identity;
        let local = ActrId::from_string_repr(&identity.claims().actr_id).map_err(|_| closed())?;
        let channel_id = channel.to_string();
        let session = if actr_front {
            ActrChannelSession::new_front(identity, &endpoint, &channel_id, now_secs())
        } else {
            ActrChannelSession::new_service(identity, &endpoint, &channel_id, now_secs())
        }
        .map_err(secure_error)?;
        let security = Arc::new(Mutex::new(session.into_inner()));
        let (tx, rx) = mpsc::channel::<Message>(PEER_RECEIVE_QUEUE_SLOTS);
        let (ready, ready_rx) = watch::channel(false);
        let cancel = transport.cancel.child_token();
        let write_cancel = cancel.child_token();
        let state = SinkState {
            transport: transport.clone(),
            channel,
            ready: ready_rx,
            security: security.clone(),
            cancel: cancel.clone(),
            write_cancel: write_cancel.clone(),
        };
        let sink = futures_util::sink::unfold(state, |mut state, message| async move {
            let send = async {
                while !*state.ready.borrow_and_update() {
                    state.ready.changed().await.map_err(|_| ws_closed())?;
                }
                match message {
                    Message::Binary(payload) => {
                        // Bound the full ciphertext batch before allocating it.
                        // This budget is separate from the socket queue so
                        // concurrent peers cannot deadlock their own writes.
                        let bytes = actr_relay_security::encrypted_bytes(payload.len())
                            .map_err(|_| ws_closed())?;
                        let _encrypted = timer::timeout(
                            timer::ids::RELAY_SUBMIT,
                            IO_TIMEOUT,
                            state
                                .transport
                                .encryption_budget
                                .clone()
                                .acquire_many_owned(bytes as u32),
                        )
                        .await
                        .map_err(|_| ws_closed())?
                        .map_err(|_| ws_closed())?;
                        let records = state
                            .security
                            .lock()
                            .await
                            .send(&payload, now_secs())
                            .map_err(|_| ws_closed())?;
                        for record in records {
                            if state
                                .transport
                                .submit(Message::Binary(
                                    encode_data(state.channel, &record).map_err(|_| ws_closed())?,
                                ))
                                .await
                                .is_err()
                            {
                                state.cancel.cancel();
                                return Err(ws_closed());
                            }
                        }
                        Ok(())
                    }
                    Message::Close(_) => {
                        state.transport.try_close(state.channel);
                        Ok(())
                    }
                    _ => Err(ws_closed()),
                }
            };
            tokio::select! {
                _ = state.cancel.cancelled() => return Err(ws_closed()),
                _ = state.write_cancel.cancelled() => return Err(ws_closed()),
                result = send => result?,
            }
            Ok::<_, WsError>(state)
        });
        let incoming = tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok);
        let conn =
            WebSocketConnection::from_encrypted_parts(Box::pin(sink), incoming, write_cancel);
        let live = Arc::new(RelayChannelLive {
            current: AtomicBool::new(false),
            write_gate: SyncRwLock::new(()),
            secure: conn.secure_cell(),
            cancel: cancel.clone(),
        });
        let entry = Arc::new(Channel {
            security,
            transport: transport.clone(),
            live,
            receive_budget: Arc::new(Semaphore::new(PEER_RECEIVE_BUDGET_BYTES)),
            receive_permits: Mutex::new(Vec::new()),
            connected: AtomicBool::new(false),
            local,
            pending_request: Mutex::new(None),
            created: tokio::time::Instant::now(),
            peer: peer.clone(),
            conn: conn.clone(),
            tx,
            ready,
            cancel,
        });
        self.channels.write().await.insert(channel, entry.clone());
        Ok(entry)
    }

    async fn handle_control(
        self: &Arc<Self>,
        control: ServerControl,
        transport: &Transport,
    ) -> NetworkResult<()> {
        match control {
            ServerControl::Incoming { channel, peer, .. } => {
                if self.install(channel, peer, transport, false).await.is_err() {
                    self.close_channel(channel).await;
                    transport.control(ClientControl::Reject { channel }).await?;
                } else {
                    transport.control(ClientControl::Accept { channel }).await?;
                }
            }
            ServerControl::Connected {
                channel,
                mut request,
                peer,
                ..
            } => {
                if let Some(request_id) = request {
                    let expected = self
                        .pending
                        .lock()
                        .unwrap()
                        .get(&request_id)
                        .map(|pending| pending.peer.clone());
                    match expected {
                        Some(expected) if expected.to_string_repr() == peer => {}
                        Some(_) => {
                            // Fail only this dial. The channel number belongs to
                            // an untrusted response and may name an unrelated
                            // live channel, so do not close or install it.
                            if let Some(pending) = self.pending.lock().unwrap().remove(&request_id)
                            {
                                let _ =
                                    pending.reply.send(Err(NetworkError::DeserializationError(
                                        "Relay response identity mismatch".into(),
                                    )));
                            }
                            return Ok(());
                        }
                        None => {
                            // A cancelled outbound dial can share an incoming
                            // channel. Keep its handshake, but never associate
                            // the expired request with that channel.
                            if self.channels.read().await.contains_key(&channel) {
                                request = None;
                            } else {
                                transport.try_close(channel);
                                return Ok(());
                            }
                        }
                    }
                }
                let entry = match self.install(channel, peer.clone(), transport, true).await {
                    Ok(entry) => entry,
                    Err(error) => {
                        // The untrusted channel id may refer to another live
                        // peer. Reject the affected dial without retiring it.
                        tracing::warn!(channel, %error, "Rejected relay channel response");
                        if let Some(request) = request
                            && let Some(pending) = self.pending.lock().unwrap().remove(&request)
                        {
                            let _ = pending.reply.send(Err(error));
                        }
                        return Ok(());
                    }
                };
                if entry.cancel.is_cancelled() || !entry.conn.is_connected() {
                    // A local close may be waiting for the old sink while a
                    // concurrent dial receives the server's accepted channel.
                    // Retire it before asking for a fresh channel; the writer
                    // preserves the Close-before-Connect control ordering.
                    let stale = {
                        let mut channels = self.channels.write().await;
                        if channels
                            .get(&channel)
                            .is_some_and(|current| Arc::ptr_eq(current, &entry))
                        {
                            channels.remove(&channel)
                        } else {
                            None
                        }
                    };
                    if let Some(stale) = stale {
                        if let Some(request) = request {
                            let mut previous = stale.pending_request.lock().await;
                            if *previous == Some(request) {
                                *previous = None;
                            }
                        }
                        stale.cancel.cancel();
                        let client = self.clone();
                        tokio::spawn(async move {
                            client.dispose_channel(channel, stale).await;
                        });
                    }
                    transport.try_close(channel);
                    if let Some(request) = request {
                        let still_pending = self.pending.lock().unwrap().contains_key(&request);
                        if still_pending {
                            transport
                                .control(ClientControl::Connect { request, peer })
                                .await?;
                        }
                    }
                    return Ok(());
                }
                if let Some(request) = request {
                    let mut pending_request = entry.pending_request.lock().await;
                    if *entry.ready.borrow() {
                        self.complete_pending(request, channel, &entry);
                    } else {
                        *pending_request = Some(request);
                    }
                }
                if !entry.connected.swap(true, Ordering::AcqRel) {
                    if let Some(first) =
                        entry.security.lock().await.start().map_err(secure_error)?
                    {
                        transport
                            .submit(Message::Binary(
                                encode_data(channel, &first).map_err(|_| closed())?,
                            ))
                            .await?;
                    }
                }
            }
            ServerControl::Closed {
                channel, request, ..
            } => {
                if let Some(request) = request {
                    if let Some(pending) = self.pending.lock().unwrap().remove(&request) {
                        let _ = pending.reply.send(Err(closed()));
                    }
                }
                self.close_channel(channel).await;
            }
            ServerControl::Error {
                request: Some(request),
                code,
            } => {
                if let Some(pending) = self.pending.lock().unwrap().remove(&request) {
                    let _ = pending
                        .reply
                        .send(Err(NetworkError::ConnectionError(format!(
                            "Relay connect rejected: {code:?}"
                        ))));
                }
            }
            ServerControl::Error { request: None, .. } => {}
            ServerControl::Welcome { .. } => {
                return Err(NetworkError::DeserializationError(
                    "Unexpected relay welcome".into(),
                ));
            }
        }
        Ok(())
    }

    async fn close_channel(&self, id: u64) {
        let entry = self.channels.write().await.remove(&id);
        if let Some(entry) = entry {
            self.dispose_channel(id, entry).await;
        }
    }

    async fn dispose_channel(&self, id: u64, entry: Arc<Channel>) {
        if let Some(request) = entry.pending_request.lock().await.take() {
            if let Some(pending) = self.pending.lock().unwrap().remove(&request) {
                let _ = pending.reply.send(Err(closed()));
            }
        }
        entry.live.retire();
        {
            let mut active = self
                .active_channels
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if active
                .get(&entry.peer)
                .and_then(Weak::upgrade)
                .is_some_and(|current| Arc::ptr_eq(&current, &entry.live))
            {
                active.remove(&entry.peer);
            }
        }
        entry.security.lock().await.close();
        entry.receive_permits.lock().await.clear();
        let mut peers = self.peers.write().await;
        if peers.get(&entry.peer) == Some(&id) {
            peers.remove(&entry.peer);
        }
        drop(peers);
        let _ = entry.conn.close().await;
    }

    async fn clear(&self) {
        let ids: Vec<_> = self.channels.read().await.keys().copied().collect();
        for id in ids {
            self.close_channel(id).await;
        }
        for (_, pending) in self.pending.lock().unwrap().drain() {
            let _ = pending.reply.send(Err(closed()));
        }
    }

    async fn remember_peer(&self, peer: &ActrId) -> NetworkResult<()> {
        let mut desired = self.desired.lock().await;
        if let Some(index) = desired.iter().position(|item| item == peer) {
            desired.remove(index);
        } else if desired.len() >= MAX_DESIRED_PEERS {
            let active = self.peers.read().await;
            let dialing = self.peer_locks.lock().await;
            let Some(index) = desired.iter().position(|item| {
                !active.contains_key(item)
                    && dialing
                        .get(item)
                        .is_none_or(|lock| lock.strong_count() == 0)
            }) else {
                return Err(NetworkError::ConnectionError(
                    "Relay peer capacity exhausted".into(),
                ));
            };
            desired.remove(index);
        }
        desired.push_back(peer.clone());
        Ok(())
    }

    async fn connect_peer(&self, peer: ActrId) -> NetworkResult<(u64, WebSocketConnection)> {
        self.remember_peer(&peer).await?;
        self.dial_peer(peer).await
    }

    async fn connect_desired_peer(
        &self,
        peer: ActrId,
    ) -> NetworkResult<(u64, WebSocketConnection)> {
        if !self.desired.lock().await.contains(&peer) {
            return Err(closed());
        }
        self.dial_peer(peer).await
    }

    async fn dial_peer(&self, peer: ActrId) -> NetworkResult<(u64, WebSocketConnection)> {
        let lock = {
            let mut locks = self.peer_locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() != 0);
            if let Some(lock) = locks.get(&peer).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(peer.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let _peer_guard = lock.lock().await;
        if let Some(id) = self.peers.read().await.get(&peer).copied() {
            if let Some(entry) = self.channels.read().await.get(&id) {
                if !entry.cancel.is_cancelled()
                    && *entry.ready.borrow()
                    && entry.conn.is_connected()
                {
                    return Ok((id, entry.conn.clone()));
                }
            }
        }
        let mut status = self.status.subscribe();
        let transport = timer::timeout(timer::ids::RELAY_SESSION_READY, CONNECT_TIMEOUT, async {
            let mut requested_refresh = false;
            loop {
                match status.borrow_and_update().clone() {
                    Status::Ready(transport) if !transport.cancel.is_cancelled() => return Ok(transport),
                    Status::Disabled if !requested_refresh => {
                        requested_refresh = true;
                        self.retry_disabled.notify_one();
                    }
                    Status::Disabled => return Err(NetworkError::NoRoute("Relay service is not advertised".into())),
                    _ => {},
                }
                tokio::select! { _ = self.shutdown.cancelled() => return Err(closed()), result = status.changed() => result.map_err(|_| closed())? }
            }
        }).await.map_err(|_| closed())??;
        let request = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            request,
            PendingRequest {
                peer: peer.clone(),
                reply: tx,
            },
        );
        let _pending_guard = PendingGuard {
            pending: self.pending.clone(),
            request,
        };
        if let Err(error) = transport
            .control(ClientControl::Connect {
                request,
                peer: peer.to_string_repr(),
            })
            .await
        {
            self.pending.lock().unwrap().remove(&request);
            return Err(error);
        }
        let result = tokio::select! {
            _ = self.shutdown.cancelled() => Err(closed()),
            result = timer::timeout(timer::ids::RELAY_CHANNEL_CONNECT, CONNECT_TIMEOUT, rx) => result.map_err(|_| closed()).and_then(|result| result.map_err(|_| closed())).and_then(|result| result),
        };
        self.pending.lock().unwrap().remove(&request);
        result
    }
}

struct RelayWire {
    client: Arc<RelayClient>,
    peer: ActrId,
    generation: u64,
    connection: SyncRwLock<Option<WebSocketConnection>>,
}
impl std::fmt::Debug for RelayWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayWire")
            .field("peer", &self.peer)
            .field("generation", &self.generation)
            .finish()
    }
}

#[async_trait]
impl WireHandle for RelayWire {
    fn connection_type(&self) -> ConnType {
        ConnType::WebSocket
    }
    fn priority(&self) -> u8 {
        1
    }
    fn verified_peer_context(&self) -> Option<Arc<VerifiedPeerContext>> {
        self.connection
            .read()
            .unwrap()
            .as_ref()
            .and_then(|connection| connection.secure_cell().verified_peer())
    }
    async fn connect(&self) -> NetworkResult<()> {
        let (_, connection) = self.client.connect_peer(self.peer.clone()).await?;
        *self.connection.write().unwrap() = Some(connection);
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connection
            .read()
            .unwrap()
            .as_ref()
            .map(WireHandle::is_connected)
            .unwrap_or(false)
    }
    async fn close(&self) -> NetworkResult<()> {
        let connection = self.connection.read().unwrap().clone();
        if let Some(connection) = connection {
            connection.close().await?;
            let mut current = self.connection.write().unwrap();
            if current
                .as_ref()
                .is_some_and(|other| Arc::ptr_eq(&other.sink(), &connection.sink()))
            {
                current.take();
            }
        }
        Ok(())
    }
    async fn get_lane(&self, payload_type: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
        if payload_type == PayloadType::MediaRtp {
            return Err(NetworkError::InvalidArgument(
                "Native media requires WebRTC".into(),
            ));
        }
        let connection = self.connection.read().unwrap().clone().ok_or_else(closed)?;
        connection.get_lane(payload_type).await
    }
    async fn get_pinned_lane(
        &self,
        payload_type: PayloadType,
        channel: &VerifiedPeerContext,
    ) -> NetworkResult<Arc<dyn DataLane>> {
        if payload_type == PayloadType::MediaRtp {
            return Err(NetworkError::InvalidArgument(
                "Native media requires WebRTC".into(),
            ));
        }
        let connection = self.connection.read().unwrap().clone().ok_or_else(closed)?;
        let id = channel.channel_id.parse::<u64>().map_err(|_| {
            NetworkError::SecureChannelNotReady("Invalid pinned relay channel ID".into())
        })?;
        let entry = self
            .client
            .channels
            .read()
            .await
            .get(&id)
            .cloned()
            .ok_or_else(closed)?;
        let sender = RelayPinnedSender::new(id, &entry);
        if !Arc::ptr_eq(&connection.sink(), &entry.conn.sink())
            || !sender.verified_channel_is_current(channel)
        {
            return Err(NetworkError::SecureChannelNotReady(
                "Pinned relay channel was replaced".into(),
            ));
        }
        let inner = connection.get_lane(payload_type).await?;
        let still_attached = self
            .connection
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.sink(), &connection.sink()));
        if !still_attached || !sender.verified_channel_is_current(channel) {
            return Err(NetworkError::SecureChannelNotReady(
                "Pinned relay channel was replaced".into(),
            ));
        }
        Ok(Arc::new(RelayPinnedLane {
            inner,
            sender,
            channel: Arc::new(channel.clone()),
            payload_type,
        }))
    }
    fn identity(&self) -> Option<WireIdentity> {
        Some(WireIdentity::WebSocket {
            peer_id: self.peer.clone(),
            session_id: self.generation,
        })
    }
    fn secure_channel_state(&self) -> SecureChannelState {
        self.connection
            .read()
            .unwrap()
            .as_ref()
            .map(WireHandle::secure_channel_state)
            .unwrap_or(SecureChannelState::Handshaking)
    }
    fn secure_epoch(&self) -> u64 {
        self.connection
            .read()
            .unwrap()
            .as_ref()
            .map(WireHandle::secure_epoch)
            .unwrap_or(0)
    }
    async fn await_secure_state_change(&self, observed: u64) {
        let connection = self.connection.read().unwrap().clone();
        if let Some(connection) = connection {
            connection.await_secure_state_change(observed).await;
        } else {
            std::future::pending::<()>().await;
        }
    }
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn now_millis() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}
pub(crate) fn secure_error(error: actr_relay_security::SecurityError) -> NetworkError {
    NetworkError::ConnectionError(error.to_string())
}

pub(crate) fn verified_peer_context(
    local_actr_id: ActrId,
    peer_actr_id: ActrId,
    channel_id: &str,
    generation: u64,
    verified: VerifiedActrChannel,
) -> NetworkResult<VerifiedPeerContext> {
    if verified.channel_id != channel_id
        || verified.peer_claims.actr_id != peer_actr_id.to_string_repr()
        || verified.peer_claims.realm != peer_actr_id.realm
        || !matches!(verified.transport_kind.as_str(), "relay" | "webrtc")
        || !verified.is_valid_at(now_secs())
    {
        return Err(NetworkError::ConnectionError(
            "Verified Actr channel context mismatch".into(),
        ));
    }
    let peer_actr_type = ActrType::from_string_repr(&verified.peer_claims.actr_type)
        .map_err(|_| NetworkError::ConnectionError("Invalid verified Actr type".into()))?;
    Ok(VerifiedPeerContext {
        local_actr_id,
        peer_actr_id,
        peer_actr_type,
        peer_member: verified.peer_claims.member,
        peer_client_key: verified.peer_claims.client_key,
        peer_role: verified.peer_claims.role,
        local_actr_public_key: verified.local_actr_public_key.to_vec(),
        peer_actr_public_key: verified.peer_actr_public_key.to_vec(),
        local_noise_public_key: verified.local_noise_public_key.to_vec(),
        peer_noise_public_key: verified.peer_noise_public_key.to_vec(),
        handshake_hash: verified.handshake_hash.to_vec(),
        transport_binding: verified.transport_binding.to_vec(),
        transport_kind: verified.transport_kind,
        channel_id: verified.channel_id,
        channel_generation: generation,
        transcript_digest: verified.transcript_digest.to_vec(),
        local_runtime_instance_id: verified.local_runtime_instance_id,
        peer_runtime_instance_id: verified.peer_runtime_instance_id,
        peer_credential_expires_at_epoch_secs: verified.expires_at,
        current_policy_binding: verified.peer_claims.policy_digest.to_vec(),
        current_state_binding: verified.peer_claims.actr_state_digest.to_vec(),
    })
}

fn secure_http_client() -> NetworkResult<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(IO_TIMEOUT)
        .build()
        .map_err(|_| closed())
}
async fn bounded_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> NetworkResult<T> {
    bounded_json_with_status(request)
        .await
        .map_err(|_| closed())
}

/// Like [`bounded_json`] but reports the HTTP status of rejected requests so
/// callers can distinguish recoverable rejections (e.g. the 403 enrollment
/// race healed by a credential reissue) from transport failures.
async fn bounded_json_with_status<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, Option<u16>> {
    let response = request.send().await.map_err(|_| None)?;
    let status = response.status().as_u16();
    let mut response = response.error_for_status().map_err(|_| Some(status))?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| None)? {
        if bytes.len() + chunk.len() > MAX_CONTROL_BYTES {
            return Err(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| None)
}

/// Enrollment failures name the stage and the Issuer's HTTP status. Reporting
/// only "Relay channel closed" hides deployment mismatches such as an Issuer
/// that predates Actr channel enrollment. The request body carries the renewal
/// token and the Actr credential, so neither it nor the response body is ever
/// included here.
fn enrollment_failed(status: Option<u16>) -> NetworkError {
    let reason = match status {
        Some(status) => {
            let status = reqwest::StatusCode::from_u16(status)
                .map(|code| code.to_string())
                .unwrap_or_else(|_| status.to_string());
            format!("Issuer returned HTTP {status}")
        }
        None => "Issuer request failed or returned an invalid response".to_owned(),
    };
    // A 400 arrives before authentication, so it usually means the Issuer does
    // not understand the enrollment schema rather than bad credentials.
    let hint = if status == Some(400) {
        "; check that the Issuer supports Actr channel enrollment"
    } else {
        ""
    };
    NetworkError::ConnectionError(format!("Relay identity enrollment failed: {reason}{hint}"))
}

impl RelayClient {
    pub(crate) async fn actr_channel_identity(&self) -> NetworkResult<Arc<ActrChannelIdentity>> {
        let snapshot = self.session.snapshot().await;
        self.certified_identity(&snapshot.actr_id.to_string_repr(), &snapshot.renewal_token)
            .await
            .map(|(_, actr)| actr)
    }

    #[tracing::instrument(name = "auth.relay_identity", skip_all, fields(endpoint = %endpoint))]
    async fn certified_identity(
        &self,
        endpoint: &str,
        _proof: &[u8],
    ) -> NetworkResult<(Arc<LocalIdentity>, Arc<ActrChannelIdentity>)> {
        let _enrollment = self.enrollment.lock().await;
        let storage_root = self.actr_storage_root.as_ref().ok_or_else(closed)?;
        for attempt in 0..2u8 {
            if self.session.phase().await
                == crate::lifecycle::session_state::SessionPhase::RealmUnavailable
            {
                return Err(NetworkError::PermissionError(
                    "Relay identity enrollment blocked: realm membership denied".into(),
                ));
            }
            // Bind the cache to the exact credential and generation. A hard rebind
            // may retain the endpoint and actr key, but must never reuse the Actr
            // certificate issued for the previous credential generation.
            let snapshot = self.session.snapshot().await;
            if snapshot.actr_id.to_string_repr() != endpoint {
                return Err(closed());
            }
            let credential = snapshot.credential.encode_to_vec();
            let credential_digest = actr_relay_security::actr_credential_digest(&credential);
            let mut state_input = credential_digest.to_vec();
            state_input.extend_from_slice(&snapshot.generation.to_be_bytes());
            let state_digest: [u8; 32] = sha2::Sha256::digest(&state_input).into();
            if let Some(identity) = self
                .local_identity
                .read()
                .await
                .as_ref()
                .filter(|identity| {
                    identity.endpoint == endpoint && identity.expires_at > now_secs() + 30
                })
                .cloned()
            {
                if let Some(actr) = self
                    .actr_identity
                    .read()
                    .await
                    .as_ref()
                    .filter(|actr| {
                        actr.claims().actr_credential_digest == credential_digest
                            && actr.claims().actr_state_digest == state_digest
                            && actr.expires_at() > now_secs() + 30
                    })
                    .cloned()
                {
                    return Ok((identity, actr));
                }
            }
            let key = IdentityKey::generate().map_err(secure_error)?;
            let claims = actr_protocol::IdentityClaims::decode(snapshot.credential.claims.as_ref())
                .map_err(|_| closed())?;
            let signer = crate::issuer_client::actr_signer_for_scoped(
                storage_root,
                &claims.realm,
                &claims.actr_type,
                self.actr_key_namespace.as_deref(),
            )
            .map_err(|_| closed())?;
            let policy_digest = sha2::Sha256::digest(
                format!(
                    "actrium.channel.policy.v1:{}",
                    claims.actr_type.to_string_repr()
                )
                .as_bytes(),
            );
            let enrollment = ActrChannelEnrollment {
                policy_digest: policy_digest.into(),
                actr_state_digest: state_digest,
                runtime_instance_id: self.runtime_instance_id.clone(),
                actr_credential: credential,
                actr_credential_digest: credential_digest,
            };
            let client = secure_http_client()?;
            let body = serde_json::to_vec(&IdentityRequest {
                endpoint: endpoint.to_owned(),
                renewal_token: snapshot.renewal_token.to_vec(),
                public_key: key.public,
                admission_commitment: key.admission_commitment(),
                actr: Some(enrollment),
            })
            .map_err(|_| closed())?;
            let actr = ActrId::from_string_repr(endpoint).map_err(|_| closed())?;
            let mut request = crate::wire::webrtc::trace::inject_span_context_to_reqwest(
                &tracing::Span::current(),
                client
                    .post(self.ais_url("relay-identity")?)
                    .header(reqwest::header::CONTENT_TYPE, "application/json"),
            );
            if let Some(key) = &self.client_key {
                let proof = key
                    .proof(
                        actr_protocol::realm_membership::ProofOp::RelayIdentity,
                        &actr.realm,
                        &body,
                    )
                    .map_err(|_| {
                        NetworkError::ConnectionError("Realm client signer unavailable".into())
                    })?;
                request =
                    request.header(actr_protocol::realm_membership::CLIENT_PROOF_HEADER, proof);
            }
            let issued: IssuedIdentity = match bounded_json_with_status(request.body(body)).await {
                Ok(issued) => issued,
                Err(status) => {
                    // A 401 typically means the enrolled Actr credential expired
                    // during an outage while the renewal token remains valid.
                    // Route the rejection through the single-flight membership
                    // authority (which also unparks signaling) and retry once.
                    if status == Some(401)
                        && attempt == 0
                        && self.recover_rejected_credential(&snapshot).await
                    {
                        continue;
                    }
                    // A first 403 may only mean the Actr key is not bound to the
                    // current credential, so reissue it and retry once. A failed
                    // heal must not replace the enrollment rejection with a
                    // generic "Relay channel closed".
                    let healed = status == Some(403)
                        && attempt == 0
                        && self.heal_actr_key_binding(&actr).await.is_ok();
                    if healed {
                        continue;
                    }
                    let error = enrollment_failed(status);
                    // Surfaced at warn because the reconnect loop otherwise
                    // logs only a debug-level generic closure, leaving an
                    // Issuer schema or credential mismatch undiagnosable.
                    tracing::warn!(error = %error, "Relay identity enrollment unsuccessful");
                    return Err(error);
                }
            };
            let actr_certificate = issued.actr_certificate.clone().ok_or_else(|| {
                NetworkError::ConnectionError(
                    "Issuer did not return an Actr channel certificate".into(),
                )
            })?;
            let actr_identity = Arc::new(
                ActrChannelIdentity::certify(
                    key.clone(),
                    signer.actr_identity_key(),
                    actr_certificate,
                    issued.issuer.clone(),
                    &actr.realm,
                    endpoint,
                    now_secs(),
                )
                .map_err(secure_error)?,
            );
            let identity = Arc::new(
                key.certify(issued, endpoint, now_secs())
                    .map_err(secure_error)?,
            );
            let current = self.session.snapshot().await;
            if current.generation != snapshot.generation
                || current.credential != snapshot.credential
            {
                continue;
            }
            {
                let mut keys = self.issuers.write().await;
                keys.retain(|_, key| key.expires_at > now_secs());
                if keys.len() >= 256 && !keys.contains_key(&identity.issued.issuer.key_id) {
                    return Err(closed());
                }
                keys.insert(
                    identity.issued.issuer.key_id,
                    identity.issued.issuer.clone(),
                );
            }
            *self.local_identity.write().await = Some(identity.clone());
            *self.actr_identity.write().await = Some(actr_identity.clone());
            return Ok((identity, actr_identity));
        }
        Err(closed())
    }

    async fn recover_rejected_credential(
        &self,
        stale_snapshot: &crate::lifecycle::session_state::SessionSnapshot,
    ) -> bool {
        if self.session.phase().await
            == crate::lifecycle::session_state::SessionPhase::RealmUnavailable
        {
            return false;
        }
        if self.session.snapshot().await.credential != stale_snapshot.credential {
            return true;
        }
        if let Some(handle) = self.membership.get() {
            let stale_revision = handle.current_revision();
            tracing::warn!(
                stale_revision,
                "Relay identity enrollment returned 401; requesting on-demand credential recovery"
            );
            match handle
                .resolve(crate::transport::AuthVerdict::Rejected, stale_revision)
                .await
            {
                crate::lifecycle::membership::MembershipResolution::Published
                | crate::lifecycle::membership::MembershipResolution::Superseded => {
                    self.session.snapshot().await.credential != stale_snapshot.credential
                }
                crate::lifecycle::membership::MembershipResolution::Deferred
                | crate::lifecycle::membership::MembershipResolution::DeferredAfter(_)
                | crate::lifecycle::membership::MembershipResolution::Denied
                | crate::lifecycle::membership::MembershipResolution::Shutdown => false,
            }
        } else if let Some(reissue) = &self.reissue {
            tracing::warn!(
                "Relay identity enrollment returned 401; re-acquiring credential via CredentialManager"
            );
            matches!(
                reissue.reacquire().await,
                crate::lifecycle::credential_manager::ReacquireOutcome::Renewed(_)
            ) || self.session.snapshot().await.credential != stale_snapshot.credential
        } else {
            false
        }
    }

    /// Bind the local Actr identity key Issuer-side by reissuing the
    /// credential. `/reissue` establishes the binding when the actr has none
    /// and mints a credential carrying the key claim the relay-identity
    /// enrollment requires. Attempted at most once per credential generation
    /// so a persistent rejection cannot rotate credentials in a loop.
    async fn heal_actr_key_binding(&self, actr: &ActrId) -> NetworkResult<()> {
        let Some(reissue) = &self.reissue else {
            return Err(closed());
        };
        let snapshot = self.session.snapshot().await;
        let digest =
            actr_relay_security::actr_credential_digest(&snapshot.credential.encode_to_vec());
        if !self.heal_attempted.lock().unwrap().insert(digest) {
            return Err(closed());
        }
        tracing::warn!(
            actr_id = %actr.to_string_repr(),
            "Relay Actr enrollment rejected (unbound Actr key); reissuing the credential to establish the binding"
        );
        match reissue.reissue_now().await {
            crate::lifecycle::credential_manager::ReacquireOutcome::Renewed(_) => Ok(()),
            outcome => {
                tracing::warn!(
                    outcome = ?outcome,
                    "Relay Actr key-binding heal failed"
                );
                Err(closed())
            }
        }
    }
    fn ais_url(&self, path: &str) -> NetworkResult<url::Url> {
        let mut url = url::Url::parse(&self.ais_endpoint).map_err(|_| closed())?;
        let secure = url::Url::parse(&self.signaling_url)
            .map_err(|_| closed())?
            .scheme()
            == "wss";
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (secure && url.scheme() != "https")
        {
            return Err(NetworkError::InvalidArgument(
                "Relay encryption requires a trusted HTTPS Issuer for WSS deployments".into(),
            ));
        }
        url.set_path(&format!("{}/{path}", url.path().trim_end_matches('/')));
        Ok(url)
    }
    #[tracing::instrument(name = "auth.relay_issuer_key", skip_all, fields(key_id = id))]
    pub(crate) async fn issuer(&self, id: u32) -> NetworkResult<IssuerKey> {
        if let Some(key) = self
            .issuers
            .read()
            .await
            .get(&id)
            .filter(|key| key.expires_at > now_secs())
            .cloned()
        {
            return Ok(key);
        }
        let realm = self.session.actr_id().await.realm;
        let key: IssuerKey =
            bounded_json(crate::wire::webrtc::trace::inject_span_context_to_reqwest(
                &tracing::Span::current(),
                secure_http_client()?.get(self.ais_url(&format!("relay-key/{realm}/{id}"))?),
            ))
            .await?;
        if key.key_id != id || key.expires_at <= now_secs() {
            return Err(closed());
        }
        let mut cache = self.issuers.write().await;
        cache.retain(|_, key| key.expires_at > now_secs());
        if cache.len() >= 256 {
            return Err(closed());
        }
        cache.insert(id, key.clone());
        Ok(key)
    }
    async fn receive_secure(
        self: &Arc<Self>,
        id: u64,
        payload: Bytes,
        transport: &Transport,
        budget: &Arc<Semaphore>,
    ) -> NetworkResult<()> {
        let Some(entry) = self.channels.read().await.get(&id).cloned() else {
            return Ok(());
        };
        if !entry.connected.load(Ordering::Acquire) {
            return Err(closed());
        }
        let reserved = receive_record_reservation(payload.len())?;
        let peer_permit = match entry
            .receive_budget
            .clone()
            .try_acquire_many_owned(reserved)
        {
            Ok(permit) => permit,
            Err(_) => {
                tracing::warn!(
                    channel_id = id,
                    peer = %entry.peer,
                    record_bytes = payload.len(),
                    reserved_bytes = reserved,
                    peer_budget_available = entry.receive_budget.available_permits(),
                    peer_budget_limit = PEER_RECEIVE_BUDGET_BYTES,
                    reason = "peer_receive_budget_exhausted",
                    "Relay channel rejected: per-peer receive byte budget exhausted"
                );
                return Err(NetworkError::ConnectionError(
                    "Relay per-peer receive byte budget exhausted".into(),
                ));
            }
        };
        let shared_permit = match budget.clone().try_acquire_many_owned(reserved) {
            Ok(permit) => permit,
            Err(_) => {
                tracing::warn!(
                    channel_id = id,
                    peer = %entry.peer,
                    record_bytes = payload.len(),
                    reserved_bytes = reserved,
                    shared_budget_available = budget.available_permits(),
                    shared_budget_limit = SHARED_RECEIVE_BUDGET_BYTES,
                    reason = "shared_receive_budget_exhausted",
                    "Relay channel rejected: shared receive byte budget exhausted"
                );
                return Err(NetworkError::ConnectionError(
                    "Relay shared receive byte budget exhausted".into(),
                ));
            }
        };
        let issuer = if let Some(id) = signing_key_id(&payload).map_err(secure_error)? {
            Some(self.issuer(id).await?)
        } else {
            None
        };
        let (received, partial) = {
            let mut session = entry.security.lock().await;
            let received = session
                .receive(&payload, issuer.as_ref(), now_secs())
                .map_err(secure_error)?;
            (received, session.buffered_bytes())
        };
        for record in received.outbound {
            transport
                .submit(Message::Binary(
                    encode_data(id, &record).map_err(|_| closed())?,
                ))
                .await?;
        }
        if received.became_ready {
            self.secure_ready(id, &entry).await?;
        }
        if let Some(application) = received.application {
            let mut permits = std::mem::take(&mut *entry.receive_permits.lock().await);
            if application.len() < 5
                || application[0] > 3
                || u32::from_be_bytes(application[1..5].try_into().unwrap()) as usize
                    != application.len() - 5
            {
                return Err(closed());
            }
            permits.push(peer_permit);
            permits.push(shared_permit);
            match entry
                .tx
                .try_send(Message::Binary(Bytes::from_owner(BudgetedPayload {
                    payload: application.into(),
                    _permits: permits,
                }))) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(
                        channel_id = id,
                        peer = %entry.peer,
                        queue_capacity = PEER_RECEIVE_QUEUE_SLOTS,
                        reason = "receive_queue_full",
                        "Relay channel rejected: receive queue is full"
                    );
                    return Err(NetworkError::ConnectionError(
                        "Relay receive queue is full".into(),
                    ));
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    tracing::warn!(
                        channel_id = id,
                        peer = %entry.peer,
                        reason = "receive_queue_closed",
                        "Relay channel rejected: receive queue is closed"
                    );
                    return Err(NetworkError::WebSocketClosed(
                        "Relay receive queue closed".into(),
                    ));
                }
            }
        } else if partial != 0 {
            let mut permits = entry.receive_permits.lock().await;
            permits.push(peer_permit);
            permits.push(shared_permit);
        }
        Ok(())
    }
    async fn secure_ready(self: &Arc<Self>, id: u64, entry: &Arc<Channel>) -> NetworkResult<()> {
        let verified = entry
            .security
            .lock()
            .await
            .verified_actr()
            .cloned()
            .ok_or_else(closed)?;
        if self.session.actr_id().await != entry.local {
            return Err(closed());
        }
        let context = verified_peer_context(
            entry.local.clone(),
            entry.peer.clone(),
            &id.to_string(),
            id,
            verified,
        )?;
        let actr_type = context.peer_actr_type.clone();
        if !entry.conn.publish_verified(context.clone()) {
            return Err(closed());
        }
        {
            let mut active = self
                .active_channels
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if entry.cancel.is_cancelled() {
                return Err(closed());
            }
            if let Some(previous) = active
                .insert(entry.peer.clone(), Arc::downgrade(&entry.live))
                .and_then(|previous| previous.upgrade())
                && !Arc::ptr_eq(&previous, &entry.live)
            {
                previous.retire();
            }
            entry.live.current.store(true, Ordering::Release);
        }
        let pinned_sender = Arc::new(RelayPinnedSender::new(id, entry));
        tokio::select! {
            _ = entry.cancel.cancelled() => return Err(closed()),
            result = self.gate.attach_relay(entry.conn.clone(), entry.peer.clone(), actr_type, pinned_sender.clone()) => {
                result.map_err(|error| NetworkError::ConnectionError(error.to_string()))?;
            }
        }
        if !pinned_sender.can_register(&context) {
            return Err(closed());
        }
        entry.ready.send_replace(true);
        self.gate.relay_ready(entry.peer.clone());
        let _ = self.remember_peer(&entry.peer).await;
        {
            let mut peers = self.peers.write().await;
            let _active = self
                .active_channels
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !pinned_sender.verified_channel_is_current(&context) {
                return Err(closed());
            }
            peers.insert(entry.peer.clone(), id);
        }
        if let Some(manager) = self.transport_manager.get().and_then(Weak::upgrade) {
            if let Some(wire) = self.existing_wire(&entry.peer).await {
                manager.adopt_relay(entry.peer.clone(), wire).await;
            }
        }
        if let Some(request) = entry.pending_request.lock().await.take() {
            self.complete_pending(request, id, entry);
        }
        Ok(())
    }

    fn complete_pending(&self, request: u64, id: u64, entry: &Channel) {
        if let Some(pending) = self.pending.lock().unwrap().remove(&request) {
            let result = if pending.peer == entry.peer {
                Ok((id, entry.conn.clone()))
            } else {
                Err(NetworkError::DeserializationError(
                    "Relay response identity mismatch".into(),
                ))
            };
            let _ = pending.reply.send(result);
        }
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

#[cfg(test)]
mod identity_cache_review_tests {
    use super::*;
    use crate::inbound::DataChunkRegistry;
    use crate::issuer_client::ActrKeySigner as _;
    use crate::lifecycle::{node::PeerTypes, session_state::SessionSnapshot};
    use crate::transport::correlation::RpcCorrelation;
    use actr_relay_security::{
        ACTR_CHANNEL_AUDIENCE, ActrChannelCertificate, ActrChannelClaims, CERTIFICATE_DOMAIN,
        Certificate, IdentityClaims as RelayIdentityClaims, signing_bytes,
    };
    use ed25519_dalek::{Signature, Signer, SigningKey, Verifier};

    fn credential(
        claims: &actr_protocol::IdentityClaims,
        issuer: &SigningKey,
    ) -> actr_protocol::AIdCredential {
        let claims = claims.encode_to_vec();
        actr_protocol::AIdCredential {
            key_id: 1,
            signature: issuer.sign(&claims).to_bytes().to_vec().into(),
            claims: claims.into(),
        }
    }

    #[tokio::test]
    async fn actr_identity_cache_tracks_credential_and_generation() {
        let root = tempfile::tempdir().unwrap();
        let actr_type = ActrType::from_string_repr("actrium/actrium-front@1.0.0").unwrap();
        let realm = "test@example.com".to_string();
        let signer = crate::issuer_client::actr_signer_for_scoped(
            root.path(),
            &realm,
            &actr_type,
            Some("tab-cache"),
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
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let response_requests = requests.clone();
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
                assert_eq!(
                    actr_enrollment.actr_credential_digest,
                    actr_relay_security::actr_credential_digest(&actr_enrollment.actr_credential)
                );
                let credential = actr_protocol::AIdCredential::decode(
                    actr_enrollment.actr_credential.as_slice(),
                )
                .unwrap();
                let signature = Signature::from_slice(&credential.signature).unwrap();
                response_issuer_signing
                    .verifying_key()
                    .verify(&credential.claims, &signature)
                    .unwrap();
                response_requests
                    .lock()
                    .unwrap()
                    .push(actr_enrollment.clone());
                let relay_claims = serde_json::to_vec(&RelayIdentityClaims {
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
                    ActrChannelCertificate::issue(&actr_claims, 1, &response_issuer_signing)
                        .unwrap();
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
            .expect(3)
            .create_async()
            .await;

        let mut claims = actr_protocol::IdentityClaims {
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
        let mut snapshot = SessionSnapshot::empty_with_id(local.clone(), 1);
        snapshot.credential = credential(&claims, &issuer_signing);
        snapshot.credential_expires_at = prost_types::Timestamp {
            seconds: claims.expires_at as i64,
            nanos: 0,
        };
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
            session.clone(),
            gate.clone(),
            CancellationToken::new(),
            Some(root.path().to_path_buf()),
            Some("tab-cache".into()),
            None,
        );
        let another_client = RelayClient::new(
            "ws://unused".into(),
            server.url(),
            None,
            session.clone(),
            gate,
            CancellationToken::new(),
            Some(root.path().to_path_buf()),
            Some("tab-cache".into()),
            None,
        );
        assert!(!client.runtime_instance_id.is_empty());
        assert_eq!(
            client.runtime_instance_id,
            another_client.runtime_instance_id
        );
        uuid::Uuid::parse_str(&client.runtime_instance_id).unwrap();

        let (_, first) = client
            .certified_identity(&endpoint, &[3; 32])
            .await
            .unwrap();
        let first_digest = first.claims().actr_credential_digest;
        let first_state = first.claims().actr_state_digest;

        claims.expires_at += 1;
        let mut renewed = session.snapshot().await;
        renewed.credential = credential(&claims, &issuer_signing);
        renewed.renewal_token = bytes::Bytes::from_static(&[4; 32]);
        session
            .update_credentials(
                renewed.credential.clone(),
                renewed.credential_expires_at,
                renewed.turn_credential.clone(),
                renewed.renewal_token.clone(),
                renewed.renewal_token_expires_at,
            )
            .await;
        let (_, second) = client
            .certified_identity(&endpoint, &[4; 32])
            .await
            .unwrap();
        assert_ne!(second.claims().actr_credential_digest, first_digest);
        assert_ne!(second.claims().actr_state_digest, first_state);

        let mut rebound = session.snapshot().await;
        rebound.generation = 2;
        session.commit_hard_rebind(rebound).await;
        let (_, third) = client
            .certified_identity(&endpoint, &[4; 32])
            .await
            .unwrap();
        assert_eq!(
            third.claims().actr_credential_digest,
            second.claims().actr_credential_digest
        );
        assert_ne!(
            third.claims().actr_state_digest,
            second.claims().actr_state_digest
        );

        let (_, cached) = client
            .certified_identity(&endpoint, &[4; 32])
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&cached, &third));
        assert_eq!(requests.lock().unwrap().len(), 3);
        mock.assert_async().await;
    }
}

#[cfg(test)]
mod write_outgoing_tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    enum ScriptedSinkMode {
        OkNow,
        OkAndCancelPin(CancellationToken),
        PendingForever,
        ErrNow,
    }

    struct ScriptedSink {
        mode: ScriptedSinkMode,
        polled: Arc<AtomicBool>,
    }

    impl futures_util::Sink<Message> for ScriptedSink {
        type Error = WsError;

        fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), WsError> {
            self.polled.store(true, Ordering::SeqCst);
            match &self.mode {
                ScriptedSinkMode::OkNow => Ok(()),
                ScriptedSinkMode::OkAndCancelPin(cancel) => {
                    cancel.cancel();
                    Ok(())
                }
                ScriptedSinkMode::PendingForever => Ok(()),
                ScriptedSinkMode::ErrNow => Err(ws_closed()),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
            match &self.mode {
                ScriptedSinkMode::PendingForever => Poll::Pending,
                ScriptedSinkMode::ErrNow => Poll::Ready(Err(ws_closed())),
                ScriptedSinkMode::OkNow | ScriptedSinkMode::OkAndCancelPin(_) => {
                    Poll::Ready(Ok(()))
                }
            }
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
            Poll::Ready(Ok(()))
        }
    }

    async fn queued_pin_fixture(
        cancel: CancellationToken,
    ) -> (
        Outgoing,
        Arc<RelayChannelLive>,
        oneshot::Receiver<Result<(), WsError>>,
    ) {
        let context = Arc::new(crate::transport::secure_channel::test_context(1));
        let secure = crate::transport::SecureCell::new_verified((*context).clone());
        let live = Arc::new(RelayChannelLive {
            current: AtomicBool::new(true),
            write_gate: SyncRwLock::new(()),
            secure,
            cancel: CancellationToken::new(),
        });
        let sem = Arc::new(Semaphore::new(1));
        let permit = sem.acquire_owned().await.unwrap();
        let (ack_tx, ack_rx) = oneshot::channel();
        let queued = Outgoing {
            message: Message::Binary(Vec::new().into()),
            ack: Some(ack_tx),
            pin: Some(QueuedPin {
                pin: RpcPin {
                    channel: context,
                    not_after_ms: now_millis() + 60_000,
                },
                live: live.clone(),
                cancel,
            }),
            _permit: None,
            _slot: permit,
            _close: None,
        };
        (queued, live, ack_rx)
    }

    #[tokio::test]
    async fn post_send_pin_retirement_keeps_shared_relay_socket() {
        let cancel = CancellationToken::new();
        let (queued, live, ack) = queued_pin_fixture(cancel.clone()).await;
        let polled = Arc::new(AtomicBool::new(false));
        let mut sink = ScriptedSink {
            mode: ScriptedSinkMode::OkAndCancelPin(cancel),
            polled: polled.clone(),
        };
        let discard = write_outgoing(&mut sink, queued).await;
        assert!(
            !discard,
            "completed write with retired pin must not kill shared socket"
        );
        assert!(polled.load(Ordering::SeqCst));
        assert!(ack.await.unwrap().is_err());
        assert!(!live.current.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn pre_poll_pin_cancel_keeps_shared_relay_socket() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (queued, live, ack) = queued_pin_fixture(cancel).await;
        let polled = Arc::new(AtomicBool::new(false));
        let mut sink = ScriptedSink {
            mode: ScriptedSinkMode::OkNow,
            polled: polled.clone(),
        };
        let discard = write_outgoing(&mut sink, queued).await;
        assert!(!discard, "pre-poll cancel must not kill shared socket");
        assert!(!polled.load(Ordering::SeqCst));
        assert!(ack.await.unwrap().is_err());
        assert!(!live.current.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn mid_poll_pin_cancel_and_sink_error_discard_socket() {
        let cancel = CancellationToken::new();
        let (queued, _live, ack) = queued_pin_fixture(cancel.clone()).await;
        let polled = Arc::new(AtomicBool::new(false));
        let mut sink = ScriptedSink {
            mode: ScriptedSinkMode::PendingForever,
            polled: polled.clone(),
        };
        let cancel_later = cancel.clone();
        let polled_check = polled.clone();
        tokio::spawn(async move {
            while !polled_check.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            cancel_later.cancel();
        });
        assert!(write_outgoing(&mut sink, queued).await);
        assert!(ack.await.unwrap().is_err());

        let (queued_err, _live_err, ack_err) = queued_pin_fixture(CancellationToken::new()).await;
        let mut err_sink = ScriptedSink {
            mode: ScriptedSinkMode::ErrNow,
            polled: Arc::new(AtomicBool::new(false)),
        };
        assert!(write_outgoing(&mut err_sink, queued_err).await);
        assert!(ack_err.await.unwrap().is_err());
    }
}
