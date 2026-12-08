//! PeerGate - Peer transport adapter (outbound)
//!
//! # Responsibilities
//! - Wrap PeerTransport (Protobuf serialization)
//! - Used for cross-process communication (WebRTC + WebSocket)
//! - Maintain pending_requests (Request/Response matching)

use super::ensure_stream_payload_type;
use crate::lifecycle::SendProjection;
use crate::request_scope::RequestScope;
#[cfg(any(test, feature = "test-utils"))]
use crate::transport::DATA_CHUNK_SEND_TIMEOUT;
use crate::transport::correlation::PendingRequestsMap;
#[cfg(any(test, feature = "test-utils"))]
use crate::transport::correlation::{CompleteOutcome, RpcCorrelation};
use crate::transport::{
    DeliveryProgress, DeliveryProgressCell, Dest, DestTransportRef, PayloadTypeExt,
    PeerSendAttempt, PeerTransport, RpcDeadline, SentTransportSlot, WireIdentity,
    new_delivery_progress_cell, observed_delivery_progress,
};
use actr_framework::Bytes;
use actr_framework::MediaSample;
use actr_protocol::prost::Message as ProstMessage;
use actr_protocol::{
    ActrError, ActrId, ActrResult, Classify, ConnectionNotReadyInfo, Direction, PayloadType,
    RpcEnvelope,
};
// The bounded readiness-waiter accounting uses HashMap unconditionally; the
// RTC cleanup tasks (also consumers on their builds) share this import.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
#[cfg(any(test, feature = "test-utils"))]
use tokio::sync::oneshot;
use tokio::sync::watch;

/// Build a stable caller-correlatable identity for one DataChunk. Stream IDs
/// identify the logical stream; the sequence suffix distinguishes chunks that
/// may be uncertain independently on the same stream.
pub(crate) fn data_chunk_operation_id(stream_id: &str, sequence: u64) -> String {
    format!("{stream_id}#{sequence}")
}

/// Build the caller-visible identity for a whole-stream delivery-uncertainty
/// event (a WebRTC session close invalidating every outstanding chunk on the
/// stream at once, where no single sequence is authoritative).
///
/// Chunk keys end in `#` followed by the decimal sequence
/// ([`data_chunk_operation_id`]); this key ends in the non-numeric marker
/// `#stream`. Because a chunk sequence is always decimal, no chunk key can
/// end in `#stream`, and this key never ends in `#` + digits — the two
/// scopes are disjoint by construction even when a stream id itself contains
/// `#` (e.g. stream `"s#4"` stream-scoped key is `"s#4#stream"`, which
/// cannot collide with the chunk key `"s#4"` of stream `"s"`).
///
/// Contract for stream-scoped uncertain-delivery emitters; exercised by the
/// hook tests today (a production stream-wide emitter adopts it on landing).
#[allow(dead_code)]
pub(crate) fn data_stream_operation_id(stream_id: &str) -> String {
    format!("{stream_id}#stream")
}

/// Minimum remaining budget a one-shot send (Tell/DataChunk) must retain
/// after route readiness before committing to a transport write. This is a
/// small absolute slice, deliberately not proportional to the caller budget:
/// a route that clears within this slice of the deadline is refused pre-send
/// (retryable `TimedOut`) instead of committing bytes whose mid-write expiry
/// would surface as terminal `DeliveryUncertain`.
const MIN_ONE_SHOT_SEND_SLICE: std::time::Duration = std::time::Duration::from_millis(25);

/// Preserve in-flight reliable RPCs across a brief sendability dip, but do not
/// let a remote-side recovery leave response waits parked until their much
/// longer business deadline.
const PENDING_RECOVERY_GRACE: Duration = Duration::from_secs(5);

/// Per-operation send authority captured at outbound admission.
///
/// Once an operation observes `ExistingOnly`, later policy relaxation must
/// not upgrade it back to `Normal`; every retry retains the strictest
/// projection observed since admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendAdmission {
    ExistingOnly,
    Normal,
}

/// One peer-gate attempt with the route's delivery-progress fact preserved.
struct GateSendAttempt {
    result: ActrResult<Option<DestTransportRef>>,
    progress: DeliveryProgress,
    /// Adapter-provided proof that no byte could have reached the transport.
    /// This is independent of `DeliveryProgress::NotAttempted`, so a lane
    /// adapter that misclassifies a post-write failure fails closed.
    proven_pre_send: bool,
}

/// Hard limits for readiness waiters.  These are deliberately conservative:
/// waiting is bounded work, not an offline payload queue.  Each class retains
/// a minimum share so a burst of one operation type cannot consume the entire
/// global budget.
///
/// Scope: these ceilings bound ONE `PeerGate` (the node builds a single
/// outbound gate per runtime, so in practice they bound the node). A host
/// constructing multiple gates gets one budget per gate — the ceilings are
/// not a node-level aggregate across gates. Byte ceilings charge the
/// serialized payload handed to the admission layer; RTC stream framing
/// adds an 8-byte fragment header per transmitted frame, which is excluded
/// from the retained-byte accounting (bounded at ~0.2% of the per-peer
/// ceiling per waiter).
const MAX_GLOBAL_WAITERS: usize = 256;
const MAX_PEER_WAITERS: usize = 64;
const MAX_GLOBAL_WAITER_BYTES: usize = 16 * 1024 * 1024;
const MAX_PEER_WAITER_BYTES: usize = 4 * 1024 * 1024;
const MIN_RPC_WAITERS: usize = 32;
const MIN_STREAM_WAITERS: usize = 32;
const MAX_RPC_WAITERS: usize = MAX_GLOBAL_WAITERS - MIN_STREAM_WAITERS;
const MAX_STREAM_WAITERS: usize = MAX_GLOBAL_WAITERS - MIN_RPC_WAITERS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaiterClass {
    Rpc,
    Stream,
}

impl WaiterClass {
    fn for_payload(payload_type: PayloadType) -> Option<Self> {
        match payload_type {
            PayloadType::RpcReliable => Some(Self::Rpc),
            PayloadType::StreamReliable => Some(Self::Stream),
            _ => None,
        }
    }
}

#[derive(Default)]
struct PeerWaiterUsage {
    waiters: usize,
    bytes: usize,
}

#[derive(Default)]
struct WaiterUsage {
    global_waiters: usize,
    global_bytes: usize,
    rpc_waiters: usize,
    stream_waiters: usize,
    peers: HashMap<ActrId, PeerWaiterUsage>,
}

/// Synchronous accounting for readiness waiters.  The lock is held only while
/// checking/incrementing counters; it is never held across an `.await`.
struct WaiterBudget {
    usage: StdMutex<WaiterUsage>,
}

impl Default for WaiterBudget {
    fn default() -> Self {
        Self {
            usage: StdMutex::new(WaiterUsage::default()),
        }
    }
}

impl WaiterBudget {
    fn try_acquire(
        self: &Arc<Self>,
        peer: &ActrId,
        class: WaiterClass,
        payload_bytes: usize,
    ) -> Option<WaiterGuard> {
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (peer_waiters, peer_bytes) = usage
            .peers
            .get(peer)
            .map(|peer_usage| (peer_usage.waiters, peer_usage.bytes))
            .unwrap_or_default();
        let class_waiters = match class {
            WaiterClass::Rpc => usage.rpc_waiters,
            WaiterClass::Stream => usage.stream_waiters,
        };
        let class_limit = match class {
            WaiterClass::Rpc => MAX_RPC_WAITERS,
            WaiterClass::Stream => MAX_STREAM_WAITERS,
        };
        let fits = usage.global_waiters < MAX_GLOBAL_WAITERS
            && class_waiters < class_limit
            && peer_waiters < MAX_PEER_WAITERS
            && usage
                .global_bytes
                .checked_add(payload_bytes)
                .is_some_and(|bytes| bytes <= MAX_GLOBAL_WAITER_BYTES)
            && peer_bytes
                .checked_add(payload_bytes)
                .is_some_and(|bytes| bytes <= MAX_PEER_WAITER_BYTES);
        if !fits {
            return None;
        }

        usage.global_waiters += 1;
        usage.global_bytes += payload_bytes;
        match class {
            WaiterClass::Rpc => usage.rpc_waiters += 1,
            WaiterClass::Stream => usage.stream_waiters += 1,
        }
        // `peer_usage` points into the map, so reacquire it after the counter
        // updates (which may have reborrowed `usage`).
        let peer_usage = usage.peers.entry(peer.clone()).or_default();
        peer_usage.waiters += 1;
        peer_usage.bytes += payload_bytes;

        Some(WaiterGuard {
            budget: Arc::clone(self),
            peer: peer.clone(),
            class,
            payload_bytes,
        })
    }

    #[cfg(test)]
    fn snapshot(&self) -> (usize, usize, usize, usize) {
        let usage = self
            .usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            usage.global_waiters,
            usage.global_bytes,
            usage.rpc_waiters,
            usage.stream_waiters,
        )
    }
}

struct WaiterGuard {
    budget: Arc<WaiterBudget>,
    peer: ActrId,
    class: WaiterClass,
    payload_bytes: usize,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut usage = self
            .budget
            .usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        usage.global_waiters = usage.global_waiters.saturating_sub(1);
        usage.global_bytes = usage.global_bytes.saturating_sub(self.payload_bytes);
        match self.class {
            WaiterClass::Rpc => usage.rpc_waiters = usage.rpc_waiters.saturating_sub(1),
            WaiterClass::Stream => usage.stream_waiters = usage.stream_waiters.saturating_sub(1),
        }
        let remove_peer = if let Some(peer_usage) = usage.peers.get_mut(&self.peer) {
            peer_usage.waiters = peer_usage.waiters.saturating_sub(1);
            peer_usage.bytes = peer_usage.bytes.saturating_sub(self.payload_bytes);
            peer_usage.waiters == 0
        } else {
            false
        };
        if remove_peer {
            usage.peers.remove(&self.peer);
        }
    }
}

impl SendAdmission {
    fn tighten(self, other: Self) -> Self {
        if self == Self::ExistingOnly || other == Self::ExistingOnly {
            Self::ExistingOnly
        } else {
            Self::Normal
        }
    }
}

/// A `SessionFactory` that never builds — the gate test seam's manager is
/// always empty, so a build attempt is a test bug.
#[cfg(feature = "test-utils")]
struct NoopSessionFactory;

#[cfg(feature = "test-utils")]
#[async_trait::async_trait]
impl crate::wire::webrtc::rtc::peer::effects::SessionFactory for NoopSessionFactory {
    async fn build(
        &self,
        _handler: Arc<crate::wire::webrtc::rtc::event_handler::WebRtcEventHandler>,
    ) -> Result<Arc<dyn crate::wire::webrtc::rtc::peer::effects::SessionOps>, webrtc::error::Error>
    {
        Err(webrtc::error::Error::Other(
            "NoopSessionFactory never builds (gate test seam)".to_string(),
        ))
    }
}

/// PeerGate - Outproc transport adapter (outbound)
///
/// # Features
/// - Protobuf serialization: serialize RpcEnvelope to byte stream
/// - Defaults to PayloadType::RpcReliable for RPC messages
/// - Maintain pending_requests for Request/Response matching
/// - Support MediaTrack sending via WebRTC
///
/// The RTC `RtcConnectionManager`'s `RtcPeerSnapshot.sendable` is the only
/// RTC preflight (RFC §"Send path and SendPermit": "PeerGate MUST delete its
/// own recovering-peer collection; the Controller Snapshot and LaneHandle are
/// the only preflight status sources"). There is no recovering/closing-peer
/// tracking here.
pub struct PeerGate {
    /// PeerTransport instance
    transport_manager: Arc<PeerTransport>,

    /// Pending requests: request_id -> (target_actr_id, response sender).
    /// RAII registration - a dropped caller future removes its own entry.
    pending_requests: PendingRequestsMap,

    /// The RTC connection manager: the RTC preflight authority.
    rtc_manager: Arc<crate::wire::webrtc::rtc::manager::RtcConnectionManager>,

    /// Live global send authority derived by the recovery supervisor.
    send_projection_rx: watch::Receiver<SendProjection>,

    /// Keep the constant Normal projection alive when no supervisor is supplied.
    /// A closed watch channel would otherwise terminate reliable route waits.
    _normal_projection_tx: Option<watch::Sender<SendProjection>>,

    /// Bounded readiness wait accounting.  Waiting never owns an unbounded
    /// payload queue; the guard is released as soon as the wait ends.
    waiter_budget: Arc<WaiterBudget>,

    /// Optional workload hook so a synchronous `DeliveryUncertain` returned
    /// to a caller is also observable through the
    /// `DataChunkDeliveryUncertain` lifecycle hook (the two channels must not
    /// disagree). Installed once by the node when it wires the workload hook
    /// observer.
    hook_callback: std::sync::OnceLock<crate::wire::webrtc::HookCallback>,
}

impl PeerGate {
    /// Create a PeerGate: the RTC `RtcConnectionManager`'s snapshot is the
    /// only RTC preflight (RFC item 5). There is no recovering/closing-peer
    /// tracking — the gate never populates or consults any.
    ///
    /// `send_projection_rx` is the recovery supervisor's live projection;
    /// nodes without a network-event handle pass `None` for the always-Normal
    /// default.
    pub(crate) fn with_rtc_manager(
        transport_manager: Arc<PeerTransport>,
        rtc_manager: Arc<crate::wire::webrtc::rtc::manager::RtcConnectionManager>,
        pending_requests: PendingRequestsMap,
        send_projection_rx: Option<watch::Receiver<SendProjection>>,
    ) -> Self {
        Self::spawn_pending_close_cleanup(&rtc_manager, &transport_manager, &pending_requests);
        Self::spawn_terminal_transport_cleanup(&rtc_manager, &transport_manager, &pending_requests);
        Self::spawn_pending_invalidated_generation_cleanup(&rtc_manager, &pending_requests);
        Self::spawn_pending_sendability_cleanup(&rtc_manager, &pending_requests);
        let (send_projection_rx, normal_projection_tx) = match send_projection_rx {
            Some(rx) => (rx, None),
            None => {
                let (tx, rx) = watch::channel(SendProjection::Normal);
                (rx, Some(tx))
            }
        };
        Self {
            transport_manager,
            pending_requests,
            rtc_manager,
            send_projection_rx,
            _normal_projection_tx: normal_projection_tx,
            waiter_budget: Arc::new(WaiterBudget::default()),
            hook_callback: std::sync::OnceLock::new(),
        }
    }

    /// Install the workload hook callback used to mirror synchronous
    /// delivery-uncertainty failures to hook observers. Installing twice is a
    /// caller bug: the first callback is retained and the ignored
    /// re-installation is logged so the lost update stays observable.
    pub fn set_hook_callback(&self, callback: crate::wire::webrtc::HookCallback) {
        if self.hook_callback.set(callback).is_err() {
            tracing::warn!(
                "workload hook callback already installed; first callback retained, ignoring re-installation"
            );
        }
    }

    /// Mirror a synchronous `DeliveryUncertain` to hook observers. The send
    /// path cannot name a session (the failure may precede session selection
    /// or travel over WebSocket), so `session_id` is reported as `None` and
    /// the reason carries the caller-visible cause. The event uses the exact
    /// caller-visible operation id (`stream_id#sequence`) so both channels
    /// reconcile on one key.
    fn emit_data_chunk_uncertain_hook(&self, operation_id: &str, cause: &str) {
        let Some(callback) = self.hook_callback.get() else {
            // Gates constructed outside the normal node wiring path have no
            // workload hook: the caller still receives the terminal error,
            // but the mirror event is dropped — surface that so the missing
            // wiring is diagnosable instead of silent.
            tracing::warn!(
                operation_id,
                cause,
                "DeliveryUncertain returned without a workload hook callback installed; mirror event dropped",
            );
            return;
        };
        {
            // The dispatcher enqueues synchronously inside the closure; the
            // returned future is a no-op handle and may be dropped.
            drop(callback(
                crate::wire::webrtc::HookEvent::DataChunkDeliveryUncertain {
                    operation_id: operation_id.to_string(),
                    session_id: None,
                    reason: format!("synchronous send classification: {cause}"),
                },
            ));
        }
    }

    /// Release pending work and retire the exact cached connection flight when
    /// a Controller reaches terminal unavailable `Idle` (for example
    /// `RecoveryExhausted`). Generation invalidation deliberately keeps the
    /// logical transport; this terminal edge removes it so the next send dials
    /// a fresh transport instead of reusing a closed ready wire.
    fn spawn_terminal_transport_cleanup(
        manager: &Arc<crate::wire::webrtc::rtc::manager::RtcConnectionManager>,
        transport_manager: &Arc<PeerTransport>,
        pending_requests: &PendingRequestsMap,
    ) {
        let mut retired = manager.subscribe_peer_transport_retired();
        let manager = Arc::downgrade(manager);
        let transports = Arc::downgrade(transport_manager);
        let pending = Arc::downgrade(pending_requests);
        tokio::spawn(async move {
            loop {
                match retired.recv().await {
                    Ok(retirement) => {
                        let peer = retirement.lifecycle.peer_id.clone();
                        let Some(pending) = pending.upgrade() else {
                            break;
                        };
                        // AwaitingSend entries are deliberately left: their
                        // send task is still resolving and a retryable
                        // release here could race the physical send into a
                        // duplicate delivery. Submitted entries rode the now
                        // retired transport, so their responses can never
                        // arrive — release them with terminal uncertainty and
                        // let caller idempotency decide.
                        pending.fail_submitted_where(
                            |target| target == &peer,
                            |_| true,
                            |request_id, _| {
                                Self::delivery_uncertain_error(
                                    Some(request_id),
                                    "terminal WebRTC transport retirement before the response arrived",
                                )
                            },
                        );

                        if let Some(transports) = transports.upgrade() {
                            let dest = Dest::peer(peer.clone());
                            match transports
                                .close_transport_if_webrtc_lifecycle(&dest, &retirement.lifecycle)
                                .await
                            {
                                Ok(true) => tracing::info!(
                                    peer = ?peer,
                                    reason = ?retirement.reason,
                                    transport_epoch = retirement.lifecycle.transport_epoch,
                                    "retired terminal WebRTC DestTransport"
                                ),
                                Ok(false) => tracing::debug!(
                                    peer = ?peer,
                                    reason = ?retirement.reason,
                                    transport_epoch = retirement.lifecycle.transport_epoch,
                                    "terminal transport already absent or replaced"
                                ),
                                Err(error) => tracing::warn!(
                                    peer = ?peer,
                                    reason = ?retirement.reason,
                                    %error,
                                    "failed to retire terminal WebRTC DestTransport"
                                ),
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "terminal-transport cleanup lagged; releasing all pending RPCs"
                        );
                        let Some(pending) = pending.upgrade() else {
                            break;
                        };
                        // Lagged: conservatively release only submitted
                        // entries with terminal uncertainty (retryable here
                        // would invite replay of possibly-delivered
                        // requests); AwaitingSend entries keep resolving
                        // through their own send tasks.
                        pending.fail_submitted_where(
                            |_| true,
                            |_| true,
                            |request_id, _| {
                                Self::delivery_uncertain_error(
                                    Some(request_id),
                                    "terminal transport retirement events were missed by the cleanup subscriber",
                                )
                            },
                        );
                        let (Some(manager), Some(transports)) =
                            (manager.upgrade(), transports.upgrade())
                        else {
                            break;
                        };
                        for retirement in manager.list_terminal_transport_retirements().await {
                            let dest = Dest::peer(retirement.lifecycle.peer_id.clone());
                            if let Err(error) = transports
                                .close_transport_if_webrtc_lifecycle(&dest, &retirement.lifecycle)
                                .await
                            {
                                tracing::warn!(
                                    peer = ?retirement.lifecycle.peer_id,
                                    %error,
                                    "failed terminal-transport reconciliation after lag"
                                );
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// Release already-sent RPCs when the manager starts explicit peer
    /// teardown. Snapshot preflight governs new sends; this edge governs the
    /// response wait that remains after bytes have entered the DataChannel.
    fn spawn_pending_close_cleanup(
        manager: &Arc<crate::wire::webrtc::rtc::manager::RtcConnectionManager>,
        transport_manager: &Arc<PeerTransport>,
        pending_requests: &PendingRequestsMap,
    ) {
        let mut closing = manager.subscribe_peer_closing();
        let transports = Arc::downgrade(transport_manager);
        let pending = Arc::downgrade(pending_requests);
        tokio::spawn(async move {
            loop {
                match closing.recv().await {
                    Ok((peer, pc_generation)) => {
                        let Some(pending) = pending.upgrade() else {
                            break;
                        };
                        // Same contract as terminal retirement: only
                        // submitted entries are released, terminally.
                        pending.fail_submitted_where(
                            |target| target == &peer,
                            |_| true,
                            |request_id, _| {
                                Self::delivery_uncertain_error(
                                    Some(request_id),
                                    "peer transport closed before the response arrived",
                                )
                            },
                        );
                        if let Some(transports) = transports.upgrade() {
                            let dest = Dest::peer(peer.clone());
                            let close_result = if pc_generation == 0 {
                                transports.close_transport(&dest).await.map(|_| true)
                            } else {
                                transports
                                    .close_transport_if_webrtc_session(&dest, &peer, pc_generation)
                                    .await
                            };
                            if let Err(error) = close_result {
                                tracing::warn!(
                                    %error,
                                    "failed to evict DestTransport after peer close"
                                );
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "peer-close cleanup lagged; conservatively releasing all pending RPCs"
                        );
                        let Some(pending) = pending.upgrade() else {
                            break;
                        };
                        pending.fail_submitted_where(
                            |_| true,
                            |_| true,
                            |request_id, _| {
                                Self::delivery_uncertain_error(
                                    Some(request_id),
                                    "peer close events were missed by the cleanup subscriber",
                                )
                            },
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// Release response waits when the Controller retires or replaces the
    /// Session that carried them. Unlike explicit close cleanup, this normally
    /// keeps the DestTransport: hard recovery replaces its generation in place
    /// and the generation-aware RTC lanes become usable after convergence.
    /// A request that has not reached a concrete lane yet must remain eligible
    /// for that replacement. Only a request already accepted by the invalidated
    /// WebRTC generation is released, and that result is explicitly uncertain
    /// rather than retryable.
    fn spawn_pending_invalidated_generation_cleanup(
        manager: &Arc<crate::wire::webrtc::rtc::manager::RtcConnectionManager>,
        pending_requests: &PendingRequestsMap,
    ) {
        let mut invalidated = manager.subscribe_peer_generation_invalidated();
        let pending = Arc::downgrade(pending_requests);
        tokio::spawn(async move {
            loop {
                match invalidated.recv().await {
                    Ok((peer, generation)) => {
                        let Some(pending) = pending.upgrade() else {
                            break;
                        };
                        let removed = pending.fail_submitted_where(
                            |target| target == &peer,
                            |identity| {
                                matches!(
                                    identity,
                                    Some(WireIdentity::WebRtc { peer_id, session_id })
                                        if peer_id == &peer && *session_id == generation
                                )
                            },
                            |request_id, _| {
                                Self::delivery_uncertain_error(
                                    Some(request_id),
                                    format!(
                                        "WebRTC generation {generation} was invalidated before the response arrived"
                                    ),
                                )
                            },
                        );
                        if removed > 0 {
                            tracing::debug!(
                                peer = ?peer,
                                generation,
                                removed,
                                "released submitted RPCs on WebRTC generation invalidation"
                            );
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "generation-invalidation cleanup lagged; conservatively releasing submitted RPCs"
                        );
                        let Some(pending) = pending.upgrade() else {
                            break;
                        };
                        // Events were missed, so any submitted RPC may ride an
                        // already-invalidated generation. Releasing with a
                        // retryable error would invite caller-side replay and
                        // duplicate delivery; surface terminal uncertainty and
                        // let each caller's idempotency policy decide.
                        pending.fail_submitted_where(
                            |_| true,
                            |_| true,
                            |request_id, _| {
                                Self::delivery_uncertain_error(
                                    Some(request_id),
                                    "WebRTC generation invalidation events were missed by the cleanup subscriber",
                                )
                            },
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// Bound pending response waits when this endpoint only learns about a
    /// remote-side recovery through its own Controller callbacks. A paired
    /// rising edge cancels the grace period, preserving the v0.14 behavior for
    /// short Soft Recovery. If the peer stays non-sendable, only correlation
    /// waiters are released; the DestTransport remains available for the
    /// Controller's generation-aware recovery path.
    fn spawn_pending_sendability_cleanup(
        manager: &Arc<crate::wire::webrtc::rtc::manager::RtcConnectionManager>,
        pending_requests: &PendingRequestsMap,
    ) {
        let mut sendability = manager.subscribe_peer_sendability_changed();
        let manager = Arc::downgrade(manager);
        let pending = Arc::downgrade(pending_requests);
        // Grace-task registry shared with the spawned tasks: each task
        // self-removes on completion (guarded by its registration id, so a
        // replaced newer task is never evicted by an older one's cleanup).
        // Without self-cleanup a peer whose last observed edge was
        // non-sendable and which is then closed/removed never sees the rising
        // edge that was the only removal path, leaking its entry forever.
        let grace_tasks = Arc::new(std::sync::Mutex::new(HashMap::<
            ActrId,
            (u64, tokio::task::JoinHandle<()>),
        >::new()));
        let grace_seq = std::sync::atomic::AtomicU64::new(1);
        tokio::spawn(async move {
            loop {
                match sendability.recv().await {
                    Ok((peer, true)) => {
                        if let Some((_, task)) =
                            grace_tasks.lock().expect("grace task map").remove(&peer)
                        {
                            task.abort();
                        }
                    }
                    Ok((peer, false)) => {
                        let task_manager = manager.clone();
                        let task_pending = pending.clone();
                        let task_peer = peer.clone();
                        let task_map = grace_tasks.clone();
                        let task_id = grace_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let task = tokio::spawn(async move {
                            // Core grace logic: wait out the grace period, then
                            // release the peer's pending waiters unless the peer
                            // recovered. Early exits fall through to the shared
                            // self-cleanup below.
                            crate::timer::sleep(
                                crate::timer::ids::PEER_PENDING_RECOVERY_GRACE,
                                PENDING_RECOVERY_GRACE,
                            )
                            .await;
                            if let Some(manager) = task_manager.upgrade()
                                && manager
                                    .get_snapshot(&task_peer)
                                    .await
                                    .is_some_and(|snapshot| snapshot.sendable)
                            {
                            } else if let Some(pending) = task_pending.upgrade() {
                                let removed = pending.fail_submitted_where(
                                    |target| target == &task_peer,
                                    |identity| {
                                        matches!(
                                            identity,
                                            Some(WireIdentity::WebRtc { peer_id, .. })
                                                if peer_id == &task_peer
                                        )
                                    },
                                    |request_id, _| {
                                        Self::delivery_uncertain_error(
                                            Some(request_id),
                                            "WebRTC peer remained non-sendable during the recovery grace period",
                                        )
                                    },
                                );
                                if removed > 0 {
                                    tracing::debug!(
                                        peer = ?task_peer,
                                        removed,
                                        "released submitted RPCs after prolonged WebRTC recovery"
                                    );
                                }
                            }
                            // Self-cleanup on every exit path: drop this task's
                            // registration unless a newer grace task for the
                            // same peer already replaced it.
                            let mut map = task_map.lock().expect("grace task map");
                            if map
                                .get(&task_peer)
                                .is_some_and(|(current_id, _)| *current_id == task_id)
                            {
                                map.remove(&task_peer);
                            }
                        });
                        let mut map = grace_tasks.lock().expect("grace task map");
                        if let Some((_, stale)) = map.insert(peer, (task_id, task)) {
                            stale.abort();
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "sendability cleanup lagged; cancelling stale recovery grace tasks"
                        );
                        for (_, (_, task)) in grace_tasks.lock().expect("grace task map").drain() {
                            task.abort();
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        for (_, (_, task)) in grace_tasks.lock().expect("grace task map").drain() {
                            task.abort();
                        }
                        break;
                    }
                }
            }
        });
    }

    fn send_projection_not_ready_error() -> ActrError {
        ActrError::ConnectionNotReady(ConnectionNotReadyInfo::without_retry_hint())
    }

    fn current_send_admission(&self) -> ActrResult<SendAdmission> {
        match *self.send_projection_rx.borrow() {
            SendProjection::Blocked => Err(Self::send_projection_not_ready_error()),
            SendProjection::ExistingOnly => Ok(SendAdmission::ExistingOnly),
            SendProjection::Normal => Ok(SendAdmission::Normal),
        }
    }

    fn tighten_with_current_projection(
        &self,
        admission: SendAdmission,
    ) -> ActrResult<SendAdmission> {
        Ok(admission.tighten(self.current_send_admission()?))
    }

    /// An empty RTC manager for gate tests: no peer ever has a controller,
    /// so the snapshot preflight admits and the injected transport drives the
    /// behavior under test.
    #[cfg(feature = "test-utils")]
    fn empty_manager_for_test() -> Arc<crate::wire::webrtc::rtc::manager::RtcConnectionManager> {
        let (signaling_tx, _drop_rx) = tokio::sync::mpsc::channel(1);
        Arc::new(
            crate::wire::webrtc::rtc::manager::RtcConnectionManager::new(
                Arc::new(NoopSessionFactory),
                signaling_tx,
            ),
        )
    }

    /// Test-support constructor (test-utils): a gate over an EMPTY RTC
    /// manager (see [`Self::empty_manager_for_test`]) with the always-Normal
    /// projection default. Lets integration tests build a gate without naming
    /// the crate-private manager/factory/projection types.
    #[cfg(feature = "test-utils")]
    pub fn for_test(transport_manager: Arc<PeerTransport>) -> Self {
        Self::with_rtc_manager(
            transport_manager,
            Self::empty_manager_for_test(),
            Arc::new(RpcCorrelation::new()),
            None,
        )
    }

    /// Handle response message (called by MessageDispatcher)
    ///
    /// # Arguments
    /// - `request_id`: Request ID
    /// - `result`: Response data (Ok) or error (Err)
    ///
    /// # Returns
    /// - `Ok(true)`: Successfully woke up waiting request
    /// - `Ok(false)`: No corresponding pending request found
    #[cfg(feature = "test-utils")]
    pub async fn handle_response(
        &self,
        request_id: &str,
        result: actr_protocol::ActrResult<Bytes>,
    ) -> ActrResult<bool> {
        Ok(matches!(
            self.pending_requests.complete(request_id, result),
            CompleteOutcome::Completed
        ))
    }

    /// Get pending requests count (for monitoring)
    #[cfg(feature = "test-utils")]
    pub async fn pending_count(&self) -> usize {
        self.pending_requests.len()
    }

    /// Register a pending request without sending on the wire.
    #[cfg(feature = "test-utils")]
    pub async fn register_pending_for_test(
        &self,
        request_id: &str,
        target: ActrId,
    ) -> oneshot::Receiver<ActrResult<Bytes>> {
        self.pending_requests
            .register(request_id.to_string(), target)
            .into_receiver()
    }

    /// Get pending_requests reference (for WebRtcGate to share)
    #[cfg(test)]
    pub(crate) fn get_pending_requests(&self) -> PendingRequestsMap {
        self.pending_requests.clone()
    }

    /// Convert ActrId to Dest
    fn actr_id_to_dest(actr_id: &ActrId) -> Dest {
        Dest::peer(actr_id.clone())
    }

    /// Serialize RpcEnvelope to bytes
    fn serialize_envelope(envelope: &RpcEnvelope) -> Vec<u8> {
        envelope.encode_to_vec()
    }

    fn stamp_envelope_direction(mut envelope: RpcEnvelope, direction: Direction) -> RpcEnvelope {
        envelope.direction = Some(direction as i32);
        envelope
    }

    /// Outbound admission. The global send projection is read before any
    /// await so globally blocked work fails fast.
    ///
    /// The RTC Controller Snapshot is the only RTC preflight (RFC item 5):
    /// a peer whose controller exists but is not sendable is withheld unless
    /// this payload has an already-ready fallback route; a peer with NO
    /// controller yet is admitted so the transport dials on demand (0.14
    /// parity: no recovery entry -> admit), which also keeps WebSocket-only
    /// destinations sendable.
    ///
    /// Bounded inconsistency, documented deliberately: the fallback exemption
    /// consults the transport-level WebSocket ready-set, while the later
    /// destination selection re-checks per-lane `is_healthy()`. The two can
    /// briefly disagree (a lane flapping healthy between the two reads), so
    /// an admitted send may find its chosen lane unhealthy and fail with a
    /// retryable error — bounded by one attempt and re-run through this same
    /// preflight, never an unsafe replay. Sharing a lane-aware probe would
    /// serialize lane health checks behind the transport lock for every
    /// preflight; this window is accepted instead.
    async fn preflight_send(
        &self,
        target: &ActrId,
        dest: &Dest,
        payload_type: PayloadType,
    ) -> ActrResult<SendAdmission> {
        let admission = self.current_send_admission()?;

        {
            if self.rtc_manager.is_closing(target).await {
                return Err(Self::send_projection_not_ready_error());
            }
            if self.rtc_send_blocked(target, dest).await
                // Re-evaluate once before rejecting. The first pass awaits
                // both the controller snapshot and the transport lock, so a
                // readiness edge or a concurrent materialization can land in
                // that window; turning either into a rejection would be a
                // false negative.
                && self.rtc_send_blocked(target, dest).await
                && (!matches!(
                    payload_type,
                    PayloadType::RpcReliable | PayloadType::StreamReliable
                ) || !self
                    .transport_manager
                    .has_ready_fallback_connection_for_payload(dest, payload_type)
                    .await)
            {
                return Err(Self::send_projection_not_ready_error());
            }
        }

        // Policy may have tightened during the snapshot await. Keep the
        // strictest projection seen by this operation.
        self.tighten_with_current_projection(admission)
    }

    /// Wait for a currently waitable route without creating a second
    /// readiness authority.  The caller already owns the operation deadline;
    /// this helper only wakes on authoritative projection, Controller, or
    /// destination ready-set changes and re-runs `preflight_send` after each
    /// wake.  Call/Tell/StreamReliable use it; latency-first and media paths
    /// retain their existing fail-fast behavior.
    async fn wait_until_route_ready(
        &self,
        target: &ActrId,
        dest: &Dest,
        payload_type: PayloadType,
        deadline: RpcDeadline,
        payload_bytes: usize,
    ) -> ActrResult<SendAdmission> {
        let waitable = matches!(
            payload_type,
            PayloadType::RpcReliable | PayloadType::StreamReliable
        );
        if !waitable {
            return self.preflight_send(target, dest, payload_type).await;
        }

        let waiter_class = WaiterClass::for_payload(payload_type)
            .expect("waitable route payloads must have a waiter class");
        let mut projection = self.send_projection_rx.clone();
        let mut snapshots = self.rtc_manager.subscribe_peer_snapshot_events();
        // Subscribe to the materialization revision BEFORE resolving the
        // destination ready-set: if the destination is absent or still
        // `Connecting` there is no ready-set to watch, and without this
        // revision subscription a later commit by another path would never
        // wake this waiter — it would expire at the outer deadline despite a
        // usable route.
        let mut materialization = self.transport_manager.watch_transports_revision();
        let mut ready = self.transport_manager.watch_ready_for(dest).await;
        // A destination that does not exist yet has no ready-set to watch, so
        // its eventual materialization (including a WebSocket fallback
        // committed by another path) must come through the manager's
        // destination-lifecycle channel — otherwise the waiter below parks
        // until the operation deadline.
        let mut dest_state = self.transport_manager.watch_dest_state();
        let mut waiter = None;
        // A single request must not enqueue the same best-effort business
        // recovery hint on every readiness wake. The Controller also
        // coalesces the reduced effect, but this latch prevents mailbox
        // traffic from amplifying while the waiter observes unrelated wake
        // sources. A later request gets a fresh latch and may submit again.
        let mut business_hint_submitted = false;

        loop {
            match self.preflight_send(target, dest, payload_type).await {
                Ok(admission) => return Ok(admission),
                Err(error @ ActrError::ConnectionNotReady(_)) => {
                    if self.rtc_manager.is_closing(target).await {
                        return Err(error);
                    }

                    let existing_only = *projection.borrow() == SendProjection::ExistingOnly;
                    if existing_only
                        && !self
                            .transport_manager
                            .has_outbound_materialization(dest)
                            .await
                    {
                        return Err(error);
                    }
                    if waiter.is_none() {
                        waiter = Some(
                            self.waiter_budget
                                .try_acquire(target, waiter_class, payload_bytes)
                                .ok_or_else(|| {
                                    ActrError::Unavailable(
                                        "outbound readiness waiter capacity exhausted".to_string(),
                                    )
                                })?,
                        );
                    }
                    deadline.ensure_remaining()?;

                    if *projection.borrow() == SendProjection::Normal {
                        if let Some(handle) = self.rtc_manager.get_controller(target).await {
                            if !business_hint_submitted {
                                business_hint_submitted = true;
                                // Controller owns lifecycle eligibility and
                                // reducer-side coalescing. Queue saturation
                                // never blocks business readiness waits.
                                if !handle.try_business_recovery_hint() {
                                    tracing::warn!(
                                        target: "actr_recovery_hint",
                                        peer = %target.to_string_repr(),
                                        payload_type = ?payload_type,
                                        "RTC business recovery hint was rejected by the controller mailbox"
                                    );
                                }
                            }
                        }
                    }

                    // A destination can be materialized while this waiter is
                    // asleep. Discover its ready-set before choosing the next
                    // wake source so a WebSocket fallback is not missed.
                    if ready.is_none() {
                        ready = self.transport_manager.watch_ready_for(dest).await;
                    }

                    let ready_changed = async {
                        match ready.as_mut() {
                            Some(watcher) => watcher.changed().await.map(|_| ()),
                            None => {
                                std::future::pending::<
                                    Result<(), tokio::sync::watch::error::RecvError>,
                                >()
                                .await
                            }
                        }
                    };

                    let snapshot_changed = async {
                        // Any snapshot revision may unblock the wait: the
                        // readiness projection is destination-wide, so there
                        // is no per-peer filtering to apply — both arms wake.
                        match snapshots.recv().await {
                            Ok(_) => Ok(()),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Ok(()),
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => Err(()),
                        }
                    };

                    tokio::select! {
                        biased;
                        changed = projection.changed() => {
                            if changed.is_err() {
                                return Err(error);
                            }
                        },
                        event = snapshot_changed => {
                            if event.is_err() {
                                return Err(error);
                            }
                        },
                        changed = dest_state.changed() => {
                            // Destination materialization (or fallback
                            // commit): the loop re-runs preflight and
                            // re-acquires the ready-set watch above.
                            if changed.is_err() {
                                return Err(error);
                            }
                        },
                        changed = ready_changed => {
                            if changed.is_err() {
                                ready = None;
                            }
                        },
                        // Destination materialization itself: a fresh
                        // destination has no ready-set to watch, so the map
                        // revision is the only wake source for a later
                        // `DestTransport` commit (e.g. another path dialing
                        // the WebSocket fallback). Cheap re-run of the loop.
                        changed = materialization.changed() => {
                            if changed.is_err() {
                                return Err(error);
                            }
                            if ready.is_none() {
                                ready = self.transport_manager.watch_ready_for(dest).await;
                            }
                        },
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Whether the RTC controller projection currently withholds business
    /// sends to `target`.
    async fn rtc_send_blocked(&self, target: &ActrId, dest: &Dest) -> bool {
        let Some(snapshot) = self.rtc_manager.get_snapshot(target).await else {
            // No controller yet: the transport dials on demand (0.14 parity).
            return false;
        };
        if snapshot.sendable {
            return false;
        }
        // `Idle` is a terminal *attempt* state, not a permanent peer
        // tombstone. A later business send must be allowed to dial again
        // after an initial build/role-negotiation failure. The manager's
        // closing tombstone still fences explicit teardown, while Recovering
        // remains fail-fast as required by the RFC sendability contract.
        if snapshot.status == actr_framework::WebRtcPeerStatus::Idle {
            return false;
        }
        // The request that created the destination flight is allowed to
        // bootstrap an initially Idle peer. Concurrent requests can observe
        // the newly-created Controller as Connecting while the same flight is
        // still short of a ready wire — including after it has been committed
        // as a `DestTransport`, which happens before the wire can carry
        // traffic. They must join that bounded materialization rather than
        // fail merely because they lost the creation race. This is transport
        // admission, not a second RTC state authority: inbound-only
        // Connecting peers without this exact destination materialization are
        // still rejected.
        if snapshot.status == actr_framework::WebRtcPeerStatus::Connecting
            && self
                .transport_manager
                .has_outbound_materialization(dest)
                .await
        {
            return false;
        }
        true
    }
}

impl PeerGate {
    /// Send data via transport with per-PayloadType retry on transient failures.
    ///
    /// Retry is applied only when `NetworkError::kind()` is `Transient`.
    /// Non-transient errors are returned immediately without retry.
    /// Retry-policy send without a caller-correlatable operation id. Only
    /// in-crate tests drive opaque-byte sends; every production path threads a
    /// stable operation identity (request id or stream id).
    #[cfg(test)]
    async fn send_with_retry(
        &self,
        dest: &Dest,
        payload_type: PayloadType,
        data: &[u8],
        admission: SendAdmission,
    ) -> ActrResult<()> {
        let policy = payload_type.retry_policy();
        self.send_with_retry_policy(dest, payload_type, data, policy, admission, None)
            .await
    }

    #[allow(clippy::too_many_arguments)] // Carries cancellation-safe delivery progress.
    async fn send_with_retry_record_identity_for_operation(
        &self,
        dest: &Dest,
        payload_type: PayloadType,
        data: &[u8],
        admission: SendAdmission,
        record: Option<&SentTransportSlot>,
        operation_id: &str,
        progress_sink: Option<&DeliveryProgressCell>,
    ) -> ActrResult<DestTransportRef> {
        let policy = payload_type.retry_policy();
        self.send_with_retry_policy_record_identity(
            dest,
            payload_type,
            data,
            policy,
            admission,
            record,
            Some(operation_id),
            progress_sink,
            None::<fn(Option<WireIdentity>)>,
        )
        .await
    }

    #[cfg(any(test, feature = "test-utils"))]
    async fn send_with_retry_policy(
        &self,
        dest: &Dest,
        payload_type: PayloadType,
        data: &[u8],
        policy: crate::transport::RetryPolicy,
        admission: SendAdmission,
        operation_id: Option<&str>,
    ) -> ActrResult<()> {
        self.send_with_retry_policy_record_identity(
            dest,
            payload_type,
            data,
            policy,
            admission,
            None,
            operation_id,
            None,
            None::<fn(Option<WireIdentity>)>,
        )
        .await
        .map(|_| ())
    }

    async fn attempt_send(
        &self,
        dest: &Dest,
        payload_type: PayloadType,
        data: &[u8],
        admission: SendAdmission,
        record: Option<&SentTransportSlot>,
        progress_sink: Option<&DeliveryProgressCell>,
    ) -> GateSendAttempt {
        match admission {
            SendAdmission::Normal => {
                let PeerSendAttempt {
                    result,
                    progress,
                    proven_pre_send,
                } = self
                    .transport_manager
                    .send_with_progress(dest, payload_type, data, record, progress_sink)
                    .await;
                GateSendAttempt {
                    result: result.map(Some).map_err(ActrError::from),
                    progress,
                    proven_pre_send,
                }
            }
            SendAdmission::ExistingOnly => {
                let attempt = self
                    .transport_manager
                    .send_existing_with_progress(dest, payload_type, data, record, progress_sink)
                    .await;
                GateSendAttempt {
                    result: attempt.result.map_err(ActrError::from),
                    progress: attempt.progress,
                    proven_pre_send: attempt.proven_pre_send,
                }
            }
        }
    }

    fn delivery_uncertain_error(
        operation_id: Option<&str>,
        error: impl std::fmt::Display,
    ) -> ActrError {
        ActrError::DeliveryUncertain {
            operation_id: operation_id.unwrap_or("unknown").to_string(),
            cause: error.to_string(),
        }
    }

    #[allow(clippy::too_many_arguments)] // Keeps send context explicit at this internal boundary.
    async fn send_once_with_admission(
        &self,
        dest: &Dest,
        payload_type: PayloadType,
        data: &[u8],
        admission: SendAdmission,
        record: Option<&SentTransportSlot>,
        operation_id: Option<&str>,
        progress_sink: Option<&DeliveryProgressCell>,
    ) -> ActrResult<DestTransportRef> {
        // Re-attempting a proven `NotAttempted` failure cannot duplicate
        // delivery (nothing entered a transport), so a single immediate
        // re-attempt is safe even for one-shot sends: it recovers pre-send
        // races (a lane invalidated between readiness and submission) without
        // weakening the at-most-once contract. Ambiguous (`Unknown`) attempts
        // still surface `DeliveryUncertain` with no replay. Worst case this
        // boundary submits a payload to a physical transport at most twice
        // per call (initial attempt + one safe reattempt); outer retry
        // policies multiply that bound by their own attempt counts.
        const MAX_SAFE_REATTEMPTS: u32 = 1;
        let mut reattempts = 0u32;
        loop {
            let admission = self.tighten_with_current_projection(admission)?;
            let attempt = self
                .attempt_send(dest, payload_type, data, admission, record, progress_sink)
                .await;
            match attempt.result {
                Ok(Some(identity)) => return Ok(identity),
                Ok(None) => return Err(Self::send_projection_not_ready_error()),
                Err(error) if attempt.progress == DeliveryProgress::Unknown => {
                    return Err(Self::delivery_uncertain_error(operation_id, error));
                }
                Err(error)
                    if attempt.progress == DeliveryProgress::NotAttempted
                        && error.is_retryable()
                        && attempt.proven_pre_send
                        && reattempts < MAX_SAFE_REATTEMPTS =>
                {
                    reattempts += 1;
                    tracing::debug!(
                        "re-attempting proven pre-send failure once ({reattempts}/{MAX_SAFE_REATTEMPTS}): {error}"
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Retry only completed, proven `NotAttempted` failures. The retry loop
    /// shares cancellation-safe progress with the Call deadline. Only a proven
    /// pre-send failure can start another attempt; an ambiguous result returns
    /// before backoff and cannot be overwritten by a later attempt.
    #[allow(clippy::too_many_arguments)] // Keeps retry context explicit at this internal boundary.
    async fn send_with_retry_policy_record_identity(
        &self,
        dest: &Dest,
        payload_type: PayloadType,
        data: &[u8],
        policy: crate::transport::RetryPolicy,
        mut admission: SendAdmission,
        record: Option<&SentTransportSlot>,
        operation_id: Option<&str>,
        progress_sink: Option<&DeliveryProgressCell>,
        mut on_first_attempt_resolved: Option<impl FnMut(Option<WireIdentity>) + Send>,
    ) -> ActrResult<DestTransportRef> {
        let mut delay = policy.initial_delay;
        let mut attempt_count = 0u32;

        loop {
            admission = self.tighten_with_current_projection(admission)?;
            let send_attempt = self
                .attempt_send(dest, payload_type, data, admission, record, progress_sink)
                .await;
            if attempt_count == 0 {
                if let Some(callback) = on_first_attempt_resolved.as_mut() {
                    callback(match &send_attempt.result {
                        Ok(Some(identity)) => identity.wire_identity.clone(),
                        _ => None,
                    });
                }
            }
            match send_attempt.result {
                Ok(Some(identity)) => return Ok(identity),
                // `ExistingOnly` with no committed destination is an
                // admission result, not a transient transport failure. Fail
                // immediately without entering the retry backoff.
                Ok(None) => return Err(Self::send_projection_not_ready_error()),
                Err(e) if send_attempt.progress == DeliveryProgress::Unknown => {
                    return Err(Self::delivery_uncertain_error(operation_id, e));
                }
                Err(e) => {
                    attempt_count += 1;
                    // Same fail-closed gate as the one-shot path: only a
                    // framework-verified proven pre-send failure may be
                    // replayed. An adapter that misclassifies a post-write
                    // failure as `NotAttempted` must not turn generic
                    // Call/DataChunk backoff into duplicate delivery.
                    let replayable = e.is_retryable() && send_attempt.proven_pre_send;
                    let remaining = policy.max_attempts.saturating_sub(attempt_count);
                    if replayable && remaining > 0 {
                        tracing::warn!(
                            attempt = attempt_count,
                            remaining,
                            error = %e,
                            "proven pre-send transient failure, retrying after {:?}",
                            delay,
                        );
                        crate::timer::sleep(crate::timer::ids::PEER_SEND_BACKOFF, delay).await;
                        // exponential backoff capped at max_delay
                        delay = (delay * 2).min(policy.max_delay);
                    } else {
                        if attempt_count > 1 {
                            tracing::warn!(
                                attempt = attempt_count,
                                error = %e,
                                replayable,
                                "send failed after {} attempt(s)",
                                attempt_count,
                            );
                        }
                        return Err(e);
                    }
                }
            }
        }
    }

    #[cfg(feature = "test-utils")]
    pub async fn send_serialized_with_zero_retry_delay_for_test(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        data: &[u8],
    ) -> ActrResult<()> {
        let dest = Self::actr_id_to_dest(target);
        let admission = self.preflight_send(target, &dest, payload_type).await?;

        let mut policy = payload_type.retry_policy();
        policy.initial_delay = std::time::Duration::ZERO;
        policy.max_delay = std::time::Duration::ZERO;
        self.send_with_retry_policy(&dest, payload_type, data, policy, admission, None)
            .await
    }

    /// Send request and wait for response (with specified PayloadType).
    ///
    /// This is primarily used by language bindings / non-generic RPC paths.
    #[cfg_attr(
        feature = "opentelemetry",
        tracing::instrument(
            skip_all,
            name = "PeerGate.send_request",
            fields(
                request_id = %envelope.request_id,
                payload_type = ?payload_type,
                target = %target
            )
        )
    )]
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn send_request_with_type(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
    ) -> ActrResult<Bytes> {
        let deadline = RpcDeadline::from_timeout_ms(envelope.timeout_ms)?;
        self.send_request_with_type_until(target, payload_type, envelope, deadline)
            .await
    }

    pub(crate) async fn prepare_rpc_peer(
        &self,
        target: &ActrId,
        deadline: RpcDeadline,
    ) -> ActrResult<()> {
        let dest = Self::actr_id_to_dest(target);
        crate::timer::timeout_at(
            crate::timer::ids::PEER_RPC_CHANNEL_DEADLINE,
            deadline.instant(),
            async {
                let admission = self
                    .wait_until_route_ready(target, &dest, PayloadType::RpcReliable, deadline, 0)
                    .await?;
                let transport = match self.tighten_with_current_projection(admission)? {
                    SendAdmission::Normal => {
                        self.transport_manager
                            .get_or_create_transport(&dest)
                            .await?
                    }
                    SendAdmission::ExistingOnly => self
                        .transport_manager
                        .get_or_materialize_existing_transport(&dest)
                        .await?
                        .ok_or_else(|| {
                            ActrError::Unavailable("Peer transport is unavailable".into())
                        })?,
                };
                transport.wait_for_rpc_lane().await.map_err(ActrError::from)
            },
        )
        .await
        .map_err(|_| ActrError::TimedOut)?
    }

    /// Send a request under an absolute deadline created by the API entry
    /// point.  Preflight, pending registration, serialization, transport
    /// selection/retry, and response waiting all share this one budget.
    pub(crate) async fn send_request_with_type_until(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
        deadline: RpcDeadline,
    ) -> ActrResult<Bytes> {
        self.send_request_until(target, payload_type, envelope, deadline, None)
            .await
    }

    pub(crate) async fn send_request_on_verified_channel(
        &self,
        target: &ActrId,
        envelope: RpcEnvelope,
        deadline: RpcDeadline,
        channel: Arc<crate::transport::VerifiedPeerContext>,
    ) -> ActrResult<Bytes> {
        let signed_channel = envelope
            .metadata
            .iter()
            .find(|entry| entry.key == crate::actrium::metadata::CHANNEL_ID);
        if channel.peer_actr_id != *target
            || signed_channel.is_none_or(|entry| entry.value != channel.channel_id)
        {
            return Err(ActrError::Internal(
                "session RPC does not match its selected Actr channel".into(),
            ));
        }
        self.send_request_until(
            target,
            PayloadType::RpcReliable,
            envelope,
            deadline,
            Some(channel),
        )
        .await
    }

    async fn send_request_until(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
        deadline: RpcDeadline,
        expected_channel: Option<Arc<crate::transport::VerifiedPeerContext>>,
    ) -> ActrResult<Bytes> {
        deadline.ensure_remaining()?;
        let envelope = Self::stamp_envelope_direction(envelope, Direction::Request);
        let dest = Self::actr_id_to_dest(target);
        let request_id = envelope.request_id.clone();
        // Serialize once up front so the waiter budget retains the full
        // envelope (payload + metadata), not just the payload: metadata-heavy
        // envelopes must not bypass the documented byte ceilings.
        let data = Self::serialize_envelope(&envelope);
        let payload_bytes = data.len();
        let progress_cell = new_delivery_progress_cell();

        let result = crate::timer::timeout_at(
            crate::timer::ids::PEER_REQUEST_DEADLINE,
            deadline.instant(),
            async {
                let admission = self
                    .wait_until_route_ready(target, &dest, payload_type, deadline, payload_bytes)
                    .await?;
                // No proportional admission floor here: a floor derived from
                // the total budget would reject usable residual budgets solely
                // because route readiness consumed more than half of it (a
                // 100 ms call whose route clears at 55 ms would refuse with
                // 45 ms still usable, and retrying with a bigger budget
                // changes the caller's timing semantics). The remaining
                // budget is still bounded by `ensure_remaining` at
                // registration and by the request deadline itself: a request
                // committed with a thin slice simply races its own deadline;
                // once submitted, an expired deadline reports uncertainty.

                // The RAII guard removes pending state on send failure,
                // response-channel closure, timeout, or caller cancellation.
                let pending = self.pending_requests.register_on_channel(
                    request_id.clone(),
                    target.clone(),
                    expected_channel,
                );
                deadline.ensure_remaining()?;

                let sent = self
                    .send_with_retry_record_identity_for_operation(
                        &dest,
                        payload_type,
                        &data,
                        admission,
                        None,
                        &request_id,
                        Some(&progress_cell),
                    )
                    .await?;
                if !self
                    .pending_requests
                    .mark_submitted(&request_id, sent.wire_identity.clone())
                {
                    tracing::debug!(
                        request_id = %request_id,
                        "pending RPC was completed while the physical send was resolving"
                    );
                }
                tracing::debug!("Sent request to {:?}", target);

                // The outer timeout owns the combined send + response budget.
                pending.recv().await
            },
        )
        .await;

        match result {
            Ok(inner) => inner,
            Err(_) => {
                // A local deadline cannot undo remote execution. Keep the
                // healthy route available to other operations and distinguish
                // a pre-send timeout from an in-flight or submitted Call.
                // Dropping the pending guard above already removed correlation.
                match observed_delivery_progress(&progress_cell) {
                    None | Some(DeliveryProgress::NotAttempted) => Err(ActrError::TimedOut),
                    Some(DeliveryProgress::SubmittedLocally) | Some(DeliveryProgress::Unknown) => {
                        Err(Self::delivery_uncertain_error(
                            Some(&request_id),
                            "call deadline elapsed after transport submission may have started",
                        ))
                    }
                }
            }
        }
    }

    /// Send request and wait for response (bidirectional communication)
    #[cfg(feature = "test-utils")]
    pub async fn send_request(&self, target: &ActrId, envelope: RpcEnvelope) -> ActrResult<Bytes> {
        self.send_request_with_type(target, PayloadType::RpcReliable, envelope)
            .await
    }

    /// Send one-way message (no response expected)
    #[cfg(feature = "test-utils")]
    pub async fn send_message(&self, target: &ActrId, envelope: RpcEnvelope) -> ActrResult<()> {
        self.send_message_with_type(target, PayloadType::RpcReliable, envelope)
            .await
    }

    /// Send an RPC response without rejecting it during the WebRTC recovery window.
    ///
    /// A response is correlated to an already-pending request at the caller. If the
    /// existing transport cannot accept it, the caller's RPC deadline remains the
    /// recovery boundary and the caller may issue a fresh request. This path still
    /// uses the reliable retry policy but never starts a new destination
    /// negotiation: it is already-committed work and therefore uses the
    /// `ExistingOnly` transport path while bypassing request preflight.
    #[cfg(feature = "test-utils")]
    pub async fn send_response(&self, target: &ActrId, envelope: RpcEnvelope) -> ActrResult<()> {
        let envelope = Self::stamp_envelope_direction(envelope, Direction::Response);
        let data = Self::serialize_envelope(&envelope);
        let dest = Self::actr_id_to_dest(target);
        self.send_with_retry_record_identity_for_operation(
            &dest,
            PayloadType::RpcReliable,
            &data,
            SendAdmission::ExistingOnly,
            None,
            &envelope.request_id,
            None,
        )
        .await
        .map(|_| ())
    }

    /// Send one-way message with specified PayloadType.
    ///
    /// One-way traffic is stamped `Direction::Tell`: the receiver dispatches
    /// the envelope but MUST NOT reply, and no pending entry is registered
    /// on this side.
    #[cfg_attr(
        feature = "opentelemetry",
        tracing::instrument(
            skip_all,
            name = "PeerGate.send_message",
            fields(
                payload_type = ?payload_type,
                target = %target
            )
        )
    )]
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn send_message_with_type(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
    ) -> ActrResult<()> {
        self.send_message_with_type_inner(target, payload_type, envelope, None)
            .await
    }

    /// Send a Tell under the absolute budget created by the runtime context.
    /// The route may reselect a lane before submission, but the payload itself
    /// is submitted at most once for this logical operation.
    pub(crate) async fn send_tell_with_type_until(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
        deadline: RpcDeadline,
    ) -> ActrResult<()> {
        self.send_scoped_tell_with_type_until(target, payload_type, envelope, deadline, None)
            .await
    }

    pub(crate) async fn send_scoped_tell_with_type_until(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
        deadline: RpcDeadline,
        dispatch_id: Option<&std::sync::OnceLock<String>>,
    ) -> ActrResult<()> {
        deadline.ensure_remaining()?;
        let envelope = Self::stamp_envelope_direction(envelope, Direction::Tell);
        let dest = Self::actr_id_to_dest(target);
        // An empty request id carries no correlation value; report the
        // documented placeholder instead of an empty operation id.
        let operation_id = if envelope.request_id.is_empty() {
            None
        } else {
            Some(envelope.request_id.clone())
        };
        // Serialize once up front so the waiter budget retains the full
        // envelope (payload + metadata), not just the payload.
        let data = Self::serialize_envelope(&envelope);
        let payload_bytes = data.len();

        // Same cancellation-classification contract as the data-chunk path:
        // a deadline that fires mid-write must surface terminal
        // `DeliveryUncertain`, not a retryable `TimedOut`.
        let progress_cell = new_delivery_progress_cell();
        match crate::timer::timeout_at(
            crate::timer::ids::OUTBOUND_TELL_DEADLINE,
            deadline.instant(),
            async {
                let admission = self
                    .wait_until_route_ready(target, &dest, payload_type, deadline, payload_bytes)
                    .await?;
                deadline.ensure_remaining()?;
                // One-shot admission floor: committing bytes with less than
                // the minimal slice left makes a mid-write expiry (terminal
                // `DeliveryUncertain`) likelier than a safe pre-send refusal.
                deadline.ensure_min_remaining(MIN_ONE_SHOT_SEND_SLICE)?;
                if let (Some(dispatch_id), Some(request_id)) = (dispatch_id, &operation_id) {
                    let _ = dispatch_id.set(request_id.clone());
                }
                self.send_once_with_admission(
                    &dest,
                    payload_type,
                    &data,
                    admission,
                    None,
                    operation_id.as_deref(),
                    Some(&progress_cell),
                )
                .await
                .map(|_| ())
            },
        )
        .await
        {
            Ok(result) => result,
            Err(_) => match observed_delivery_progress(&progress_cell) {
                None | Some(DeliveryProgress::NotAttempted) => Err(ActrError::TimedOut),
                Some(DeliveryProgress::SubmittedLocally) | Some(DeliveryProgress::Unknown) => {
                    Err(Self::delivery_uncertain_error(
                        operation_id.as_deref(),
                        "tell send deadline elapsed after transport submission",
                    ))
                }
            },
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    async fn send_message_with_type_inner(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
        send_timeout: Option<Duration>,
    ) -> ActrResult<()> {
        // Explicit caller deadlines use the one-shot, progress-aware Tell
        // path so cancellation after local submission is terminal
        // `DeliveryUncertain`, never a retryable `TimedOut`. The no-deadline
        // compatibility entry point retains the historical per-payload retry
        // policy used by the low-level RpcSignal tests and callers.
        if let Some(send_timeout) = send_timeout {
            let deadline = RpcDeadline::from_duration(send_timeout);
            return self
                .send_tell_with_type_until(target, payload_type, envelope, deadline)
                .await;
        }

        let envelope = Self::stamp_envelope_direction(envelope, Direction::Tell);
        let data = Self::serialize_envelope(&envelope);
        let dest = Self::actr_id_to_dest(target);
        let admission = self.preflight_send(target, &dest, payload_type).await?;
        self.send_with_retry_record_identity_for_operation(
            &dest,
            payload_type,
            &data,
            admission,
            None,
            &envelope.request_id,
            None,
        )
        .await
        .map(|_| ())
    }

    /// Send a media sample through the peer's outbound track writer.
    pub async fn send_media_sample(
        &self,
        target: &ActrId,
        track_id: &str,
        sample: MediaSample,
    ) -> ActrResult<()> {
        let dest = Self::actr_id_to_dest(target);
        let admission = self
            .preflight_send(target, &dest, PayloadType::MediaRtp)
            .await?;
        self.tighten_with_current_projection(admission)?;

        let Some(handle) = self.rtc_manager.get_controller(target).await else {
            return Err(Self::send_projection_not_ready_error());
        };
        handle
            .send_media_sample(track_id, &sample)
            .await
            .map_err(|e| ActrError::Unavailable(format!("WebRTC send failed: {e}")))
    }

    /// Add a media track to the peer connection and renegotiate it.
    /// The controller may establish the connection first. Renegotiation is
    /// offerer-only (RFC-0504 §"Deliberate regressions").
    pub async fn add_media_track(
        &self,
        target: &ActrId,
        track_id: &str,
        codec: &str,
        media_type: &str,
    ) -> ActrResult<()> {
        let dest = Self::actr_id_to_dest(target);
        let admission = self
            .preflight_send(target, &dest, PayloadType::MediaRtp)
            .await?;
        if self.tighten_with_current_projection(admission)? == SendAdmission::ExistingOnly {
            return Err(Self::send_projection_not_ready_error());
        }

        let handle = self.rtc_manager.ensure_controller(target.clone()).await;
        handle
            .connect()
            .await
            .map_err(|_| Self::send_projection_not_ready_error())?;

        // The track needs an active session; wait (bounded) for the peer to
        // reach sendable, watching the snapshot rather than polling.
        let mut rx = handle.subscribe();
        let ready = crate::timer::timeout(
            crate::timer::ids::WEBRTC_PEER_SENDABLE,
            std::time::Duration::from_secs(10),
            async move {
                loop {
                    if rx.borrow().sendable {
                        return;
                    }
                    if rx.changed().await.is_err() {
                        return;
                    }
                }
            },
        )
        .await;
        if ready.is_err() || !handle.snapshot().sendable {
            return Err(Self::send_projection_not_ready_error());
        }

        handle
            .add_media_track(track_id, codec, media_type)
            .await
            .map_err(|e| ActrError::Unavailable(format!("WebRTC add track failed: {e}")))
    }

    /// Remove a media track from the peer connection and renegotiate it.
    pub async fn remove_media_track(&self, target: &ActrId, track_id: &str) -> ActrResult<()> {
        let dest = Self::actr_id_to_dest(target);
        let admission = self
            .preflight_send(target, &dest, PayloadType::MediaRtp)
            .await?;
        if self.tighten_with_current_projection(admission)? == SendAdmission::ExistingOnly {
            return Err(Self::send_projection_not_ready_error());
        }

        let Some(handle) = self.rtc_manager.get_controller(target).await else {
            return Err(ActrError::Unavailable(format!(
                "track not found: {track_id} (no connection to peer)"
            )));
        };
        handle
            .remove_media_track(track_id)
            .await
            .map_err(|e| ActrError::Unavailable(format!("WebRTC remove track failed: {e}")))
    }

    /// Send DataChunk (Fast Path)
    ///
    /// # Parameters
    /// - `target`: Target Actr ID
    /// - `payload_type`: PayloadType (StreamReliable or StreamLatencyFirst)
    /// - `stream_id`: DataChunk identifier already known before serialization
    /// - `data`: Serialized DataChunk bytes
    /// - `operation_id`: caller-derived identity for this logical send
    ///   (`stream_id#sequence` from the still-decoded `DataChunk`), threaded
    ///   through unchanged so one send can never surface under two
    ///   reconciliation keys
    ///
    /// # Implementation Note
    /// Sends via PeerTransport using WebRTC DataChannel or WebSocket
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn send_data_chunk(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        stream_id: &str,
        data: Bytes,
        operation_id: &str,
    ) -> ActrResult<()> {
        self.send_data_chunk_with_timeout(
            target,
            payload_type,
            stream_id,
            data,
            DATA_CHUNK_SEND_TIMEOUT,
            operation_id,
        )
        .await
    }

    #[cfg(any(test, feature = "test-utils"))]
    async fn send_data_chunk_with_timeout(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        stream_id: &str,
        data: Bytes,
        send_timeout: Duration,
        operation_id: &str,
    ) -> ActrResult<()> {
        let deadline = RpcDeadline::from_duration(send_timeout);
        self.send_data_chunk_until(
            target,
            payload_type,
            stream_id,
            data,
            deadline,
            operation_id,
        )
        .await
    }

    pub(crate) async fn send_data_chunk_until(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        stream_id: &str,
        data: Bytes,
        deadline: RpcDeadline,
        operation_id: &str,
    ) -> ActrResult<()> {
        self.send_data_chunk_scoped_until(
            target,
            payload_type,
            stream_id,
            data,
            deadline,
            operation_id,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_data_chunk_scoped_until(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        stream_id: &str,
        data: Bytes,
        deadline: RpcDeadline,
        operation_id: &str,
        scope: Option<&RequestScope>,
    ) -> ActrResult<()> {
        tracing::debug!(
            "PeerGate::send_data_chunk to {:?}, stream_id={}, payload_type={:?}, size={} bytes",
            target,
            stream_id,
            payload_type,
            data.len()
        );

        ensure_stream_payload_type(payload_type)?;

        // Convert ActrId to Dest
        let dest = Self::actr_id_to_dest(target);

        // Delivery uncertainty on a session close mid-flight is surfaced by
        // the RTC lane send itself (RtcSendError::DataChunkDeliveryUncertain
        // mapped at the transport boundary); no separate tracker lives here.
        //
        // Reclaim semantics: unlike the retired 0.14 path (which recorded the
        // chosen transport in a sent-slot and force-closed it on deadline
        // expiry), the RTC architecture makes the Controller's recovery the
        // canonical reclaim mechanism — the recovery deadline, ICE/DTLS state
        // monitoring, and terminal transport cleanup retire an unhealthy
        // session. A chunk-send timeout therefore only fails this send; it
        // deliberately does not tear down the transport (a timeout is not
        // proof the transport is bad — the remote may simply be slow).
        //
        // The progress cell survives cancellation of the send future: the
        // transport records the delivery fact the moment it exists, so the
        // cancellation and deadline handling can tell "cancelled before any transport write"
        // (retryable `TimedOut`) apart from "cancelled with bytes possibly in
        // flight" (terminal `DeliveryUncertain` — the data-chunk path has no
        // dedup, so an automatic replay could deliver the payload twice).
        let progress_cell = new_delivery_progress_cell();
        let send = crate::timer::timeout_at(
            crate::timer::ids::OUTBOUND_DATA_CHUNK_DEADLINE,
            deadline.instant(),
            async {
                let admission = self
                    .wait_until_route_ready(target, &dest, payload_type, deadline, data.len())
                    .await?;
                deadline.ensure_remaining()?;
                // One-shot admission floor: committing bytes with less than
                // the minimal slice left makes a mid-write expiry (terminal
                // `DeliveryUncertain`) likelier than a safe pre-send refusal.
                deadline.ensure_min_remaining(MIN_ONE_SHOT_SEND_SLICE)?;
                self.send_once_with_admission(
                    &dest,
                    payload_type,
                    &data,
                    admission,
                    None,
                    Some(operation_id),
                    Some(&progress_cell),
                )
                .await
            },
        );
        let outcome = tokio::select! {
            biased;
            _ = RequestScope::wait_cancelled(scope) => None,
            result = send => result.ok(),
        };
        match outcome {
            Some(Ok(_identity)) => Ok(()),
            Some(Err(e)) => {
                if let ActrError::DeliveryUncertain { cause, .. } = &e {
                    self.emit_data_chunk_uncertain_hook(operation_id, cause);
                }
                Err(e)
            }
            None => match observed_delivery_progress(&progress_cell) {
                None | Some(DeliveryProgress::NotAttempted) => Err(ActrError::TimedOut),
                Some(DeliveryProgress::SubmittedLocally) | Some(DeliveryProgress::Unknown) => {
                    let cause = "data chunk send was interrupted after transport submission";
                    self.emit_data_chunk_uncertain_hook(operation_id, cause);
                    Err(Self::delivery_uncertain_error(Some(operation_id), cause))
                }
            },
        }
    }
}

impl Drop for PeerGate {
    fn drop(&mut self) {
        tracing::debug!("PeerGate dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timer::timeout;
    use crate::transport::{
        ConnType, DataLane, NetworkError, NetworkResult, WireBuilder, WireHandle,
    };
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_actr_id(serial_number: u64) -> ActrId {
        ActrId {
            realm: "test@example.com".to_string(),
            serial_number,
        }
    }

    fn envelope_with_direction(direction: Option<i32>) -> RpcEnvelope {
        RpcEnvelope {
            request_id: "req-direction".to_string(),
            route_key: "pkg.Service.Method".to_string(),
            direction,
            ..Default::default()
        }
    }

    #[test]
    fn data_chunk_operation_id_distinguishes_sequences() {
        assert_ne!(
            data_chunk_operation_id("stream-1", 4),
            data_chunk_operation_id("stream-1", 5)
        );
        assert_eq!(data_chunk_operation_id("stream-1", 4), "stream-1#4");
    }

    #[test]
    fn data_stream_operation_id_never_collides_with_chunk_keys() {
        // Stream ids are unconstrained protobuf strings and may contain `#`.
        // The stream-scoped key must therefore stay disjoint from every
        // chunk-scoped key by construction, not by convention.
        assert_eq!(data_stream_operation_id("s"), "s#stream");
        assert_ne!(
            data_stream_operation_id("s#4"),
            data_chunk_operation_id("s", 4),
            "a stream literally named `s#4` must not collide with stream `s` sequence 4"
        );
        // Exhaustive over the digit-tail rule: a chunk key always ends in
        // `#` + decimal digits, a stream key always ends in `#stream`.
        for (stream, sequence) in [("s", 4u64), ("s#4", 5), ("a#b#c", 123)] {
            let chunk_key = data_chunk_operation_id(stream, sequence);
            assert!(
                chunk_key.rsplit_once('#').is_some_and(|(_, seq)| {
                    !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit())
                }),
                "chunk keys end in #digits: {chunk_key}"
            );
            assert_ne!(
                chunk_key,
                data_stream_operation_id(stream),
                "scopes must stay disjoint for stream {stream:?}"
            );
        }
    }

    #[test]
    fn stamp_envelope_direction_overwrites_missing_and_mismatched_values() {
        let request =
            PeerGate::stamp_envelope_direction(envelope_with_direction(None), Direction::Request);
        assert_eq!(request.direction, Some(Direction::Request as i32));

        let response = PeerGate::stamp_envelope_direction(
            envelope_with_direction(Some(Direction::Request as i32)),
            Direction::Response,
        );
        assert_eq!(response.direction, Some(Direction::Response as i32));

        // One-way message path: stamps Tell even over a stale Request label.
        let tell = PeerGate::stamp_envelope_direction(
            envelope_with_direction(Some(Direction::Request as i32)),
            Direction::Tell,
        );
        assert_eq!(tell.direction, Some(Direction::Tell as i32));
    }

    #[derive(Debug)]
    struct RetryFailingLane {
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl DataLane for RetryFailingLane {
        async fn send(&self, _data: bytes::Bytes) -> NetworkResult<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(NetworkError::ConnectionError(
                "send still unavailable".into(),
            ))
        }

        fn lane_type(&self) -> &'static str {
            "retry-failing"
        }
    }

    #[derive(Debug)]
    struct ReadyWebSocketWire {
        lane: Arc<RetryFailingLane>,
    }

    #[async_trait]
    impl WireHandle for ReadyWebSocketWire {
        fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
            crate::transport::SecureChannelState::Verified
        }
        fn verified_peer_context(
            &self,
        ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
            Some(std::sync::Arc::new(
                crate::transport::secure_channel::test_context(1),
            ))
        }
        fn connection_type(&self) -> ConnType {
            ConnType::WebSocket
        }

        fn priority(&self) -> u8 {
            1
        }

        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn close(&self) -> NetworkResult<()> {
            Ok(())
        }

        async fn get_lane(&self, _payload_type: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
            Ok(self.lane.clone())
        }
    }

    struct RetryFailingWireBuilder {
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WireBuilder for RetryFailingWireBuilder {
        async fn create_connections(
            &self,
            _dest: &Dest,
        ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
            Ok(vec![Arc::new(ReadyWebSocketWire {
                lane: Arc::new(RetryFailingLane {
                    attempts: self.attempts.clone(),
                }),
            })])
        }
    }

    #[derive(Debug)]
    struct SuccessfulLane {
        sends: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl DataLane for SuccessfulLane {
        async fn send(&self, _data: bytes::Bytes) -> NetworkResult<()> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn lane_type(&self) -> &'static str {
            "successful"
        }
    }

    #[derive(Debug)]
    struct ReadySuccessfulWire {
        sends: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WireHandle for ReadySuccessfulWire {
        fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
            crate::transport::SecureChannelState::Verified
        }
        fn verified_peer_context(
            &self,
        ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
            Some(std::sync::Arc::new(
                crate::transport::secure_channel::test_context(1),
            ))
        }
        fn connection_type(&self) -> ConnType {
            ConnType::WebSocket
        }

        fn priority(&self) -> u8 {
            1
        }

        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn close(&self) -> NetworkResult<()> {
            Ok(())
        }

        async fn get_lane(&self, _payload_type: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
            Ok(Arc::new(SuccessfulLane {
                sends: self.sends.clone(),
            }))
        }
    }

    struct CountingSuccessfulWireBuilder {
        builds: Arc<AtomicUsize>,
        sends: Arc<AtomicUsize>,
    }

    #[derive(Debug)]
    struct LifecycleWebRtcWire {
        lifecycle: crate::transport::WebRtcTransportLifecycle,
        close_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WireHandle for LifecycleWebRtcWire {
        fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
            crate::transport::SecureChannelState::Verified
        }
        fn verified_peer_context(
            &self,
        ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
            Some(std::sync::Arc::new(
                crate::transport::secure_channel::test_context(1),
            ))
        }
        fn connection_type(&self) -> ConnType {
            ConnType::WebRTC
        }

        fn priority(&self) -> u8 {
            1
        }

        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn close(&self) -> NetworkResult<()> {
            self.close_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn get_lane(&self, _payload_type: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
            Ok(Arc::new(SuccessfulLane {
                sends: Arc::new(AtomicUsize::new(0)),
            }))
        }

        fn webrtc_transport_lifecycle(&self) -> Option<crate::transport::WebRtcTransportLifecycle> {
            Some(self.lifecycle.clone())
        }
    }

    struct LifecycleWireBuilder {
        wire: Arc<LifecycleWebRtcWire>,
        builds: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WireBuilder for LifecycleWireBuilder {
        async fn create_connections(
            &self,
            _dest: &Dest,
        ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            Ok(vec![self.wire.clone()])
        }
    }

    #[derive(Debug)]
    struct ReadyWebRtcCallWire {
        lane: Arc<SuccessfulLane>,
        peer_id: ActrId,
        session_id: u64,
    }

    #[async_trait]
    impl WireHandle for ReadyWebRtcCallWire {
        fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
            crate::transport::SecureChannelState::Verified
        }
        fn verified_peer_context(
            &self,
        ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
            Some(std::sync::Arc::new(
                crate::transport::secure_channel::test_context(1),
            ))
        }
        fn connection_type(&self) -> ConnType {
            ConnType::WebRTC
        }

        fn priority(&self) -> u8 {
            1
        }

        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn close(&self) -> NetworkResult<()> {
            Ok(())
        }

        async fn get_lane(&self, _payload_type: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
            Ok(self.lane.clone())
        }

        fn identity(&self) -> Option<WireIdentity> {
            Some(WireIdentity::WebRtc {
                peer_id: self.peer_id.clone(),
                session_id: self.session_id,
            })
        }
    }

    struct ReadyWebRtcCallWireBuilder {
        wire: Arc<ReadyWebRtcCallWire>,
    }

    #[async_trait]
    impl WireBuilder for ReadyWebRtcCallWireBuilder {
        async fn create_connections(
            &self,
            _dest: &Dest,
        ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
            Ok(vec![self.wire.clone()])
        }
    }

    #[async_trait]
    impl WireBuilder for CountingSuccessfulWireBuilder {
        async fn create_connections(
            &self,
            _dest: &Dest,
        ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            Ok(vec![Arc::new(ReadySuccessfulWire {
                sends: self.sends.clone(),
            })])
        }
    }

    fn gate_with_projection(
        projection: SendProjection,
    ) -> (
        PeerGate,
        Arc<PeerTransport>,
        watch::Sender<SendProjection>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let builds = Arc::new(AtomicUsize::new(0));
        let sends = Arc::new(AtomicUsize::new(0));
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(CountingSuccessfulWireBuilder {
                builds: builds.clone(),
                sends: sends.clone(),
            }),
        ));
        let pending_requests: PendingRequestsMap = Arc::new(RpcCorrelation::new());
        let (projection_tx, projection_rx) = watch::channel(projection);
        let gate = PeerGate::with_rtc_manager(
            transport.clone(),
            PeerGate::empty_manager_for_test(),
            pending_requests,
            Some(projection_rx),
        );
        (gate, transport, projection_tx, builds, sends)
    }

    #[tokio::test]
    async fn blocked_projection_times_out_before_pending_registration_or_build() {
        let (gate, _transport, _projection_tx, builds, _sends) =
            gate_with_projection(SendProjection::Blocked);
        let target = test_actr_id(2);
        let envelope = RpcEnvelope {
            request_id: "blocked-request".to_string(),
            timeout_ms: 1_000,
            ..Default::default()
        };

        let error = gate
            .send_request_with_type(&target, PayloadType::RpcReliable, envelope)
            .await
            .expect_err("blocked projection must time out before admitting work");

        assert!(matches!(error, ActrError::TimedOut));
        assert!(gate.get_pending_requests().len() == 0);
        assert_eq!(builds.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn request_deadline_covers_preflight_wait() {
        let (gate, transport, _projection_tx, builds, sends) =
            gate_with_projection(SendProjection::Normal);
        let gate = Arc::new(gate);
        let target = test_actr_id(2);

        // Keep a healthy committed transport in the map. Expiring before the
        // send phase must not run the transport-reclaim path against it.
        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("preparing a healthy transport should succeed");
        assert_eq!(transport.dest_count().await, 1);

        // Hold the manager peers-map write lock so the preflight `is_closing`
        // read blocks. A caller deadline must bound this wait even though no
        // pending request or transport send has started yet.
        let preflight_guard = gate.rtc_manager.hold_peers_write_for_test().await;
        let request_gate = Arc::clone(&gate);
        let request = tokio::spawn(async move {
            request_gate
                .send_request_with_type(
                    &target,
                    PayloadType::RpcReliable,
                    RpcEnvelope {
                        request_id: "preflight-deadline".to_string(),
                        timeout_ms: 100,
                        ..Default::default()
                    },
                )
                .await
        });

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        assert!(
            request.is_finished(),
            "preflight lock wait must be covered by the request deadline"
        );

        let error = request
            .await
            .expect("request task should not panic")
            .expect_err("blocked preflight should time out");
        assert!(matches!(error, ActrError::TimedOut), "got {error:?}");
        assert!(gate.get_pending_requests().len() == 0);
        tokio::task::yield_now().await;
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(
            transport.dest_count().await,
            1,
            "pre-send timeout must not close a healthy transport"
        );

        drop(preflight_guard);
    }

    #[tokio::test(start_paused = true)]
    async fn call_deadline_after_submission_is_delivery_uncertain() {
        let (gate, transport, _projection_tx, builds, sends) =
            gate_with_projection(SendProjection::Normal);
        let target = test_actr_id(2);
        let request_id = "call-response-deadline";

        // The lane accepts the request, but no response is injected.
        let error = gate
            .send_request_with_type(
                &target,
                PayloadType::RpcReliable,
                RpcEnvelope {
                    request_id: request_id.to_string(),
                    timeout_ms: 100,
                    ..Default::default()
                },
            )
            .await
            .expect_err("a submitted Call without a response must expire");

        assert!(matches!(
            &error,
            ActrError::DeliveryUncertain { operation_id, .. } if operation_id == request_id
        ));
        assert!(!error.is_retryable());
        assert_eq!(gate.pending_requests.len(), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        tokio::task::yield_now().await;
        assert_eq!(transport.dest_count().await, 1);

        // A missing response does not invalidate the route for other work.
        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("the same route must remain usable after a Call deadline");
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(sends.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn existing_only_without_transport_fails_without_build_or_retry() {
        let (gate, _transport, _projection_tx, builds, sends) =
            gate_with_projection(SendProjection::ExistingOnly);

        let error = gate
            .send_message_with_type(
                &test_actr_id(2),
                PayloadType::RpcReliable,
                RpcEnvelope::default(),
            )
            .await
            .expect_err("existing-only admission requires a reusable physical connection");

        assert!(matches!(error, ActrError::ConnectionNotReady(_)));
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);

        let chunk_error = gate
            .send_data_chunk_with_timeout(
                &test_actr_id(2),
                PayloadType::StreamReliable,
                "existing-only-stream",
                Bytes::from_static(b"chunk"),
                Duration::from_secs(1),
                "existing-only-stream",
            )
            .await
            .expect_err("data-chunk send must use the same no-create admission");
        assert!(matches!(chunk_error, ActrError::ConnectionNotReady(_)));
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    fn test_media_sample() -> MediaSample {
        MediaSample {
            data: Bytes::from_static(b"frame"),
            timestamp: 0,
            codec: "OPUS".to_string(),
            media_type: actr_framework::MediaType::Audio,
        }
    }

    #[tokio::test]
    async fn blocked_projection_rejects_media_operations_before_coordinator_access() {
        let (gate, _transport, _projection_tx, builds, sends) =
            gate_with_projection(SendProjection::Blocked);
        let target = test_actr_id(2);

        let sample_error = gate
            .send_media_sample(&target, "audio", test_media_sample())
            .await
            .expect_err("blocked projection must reject media samples");
        assert!(matches!(sample_error, ActrError::ConnectionNotReady(_)));

        let track_error = gate
            .add_media_track(&target, "audio", "OPUS", "audio")
            .await
            .expect_err("blocked projection must reject media track negotiation");
        assert!(matches!(track_error, ActrError::ConnectionNotReady(_)));

        let remove_error = gate
            .remove_media_track(&target, "audio")
            .await
            .expect_err("blocked projection must reject media track renegotiation");
        assert!(matches!(remove_error, ActrError::ConnectionNotReady(_)));
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    /// ExistingOnly admission: media work on a peer with no live session
    /// fails fast with ConnectionNotReady (samples pass the projection check
    /// but find no controller; topology changes are rejected at the tighten
    /// step) and nothing reaches the transport.
    #[tokio::test]
    async fn existing_only_media_ops_fail_fast_without_a_session() {
        let (gate, _transport, _projection_tx, builds, sends) =
            gate_with_projection(SendProjection::ExistingOnly);
        let target = test_actr_id(2);

        let sample_error = gate
            .send_media_sample(&target, "audio", test_media_sample())
            .await
            .expect_err("a sample with no live session must fail fast");
        assert!(matches!(sample_error, ActrError::ConnectionNotReady(_)));

        let track_error = gate
            .add_media_track(&target, "audio", "OPUS", "audio")
            .await
            .expect_err("existing-only projection must not start track negotiation");
        assert!(matches!(track_error, ActrError::ConnectionNotReady(_)));

        let remove_error = gate
            .remove_media_track(&target, "audio")
            .await
            .expect_err("existing-only projection must not start track renegotiation");
        assert!(matches!(remove_error, ActrError::ConnectionNotReady(_)));
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn normal_projection_builds_but_existing_only_reuses_the_commit() {
        let (gate, _transport, projection_tx, builds, sends) =
            gate_with_projection(SendProjection::Normal);
        let target = test_actr_id(2);

        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("normal projection should establish and send");
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(sends.load(Ordering::SeqCst), 1);

        projection_tx.send_replace(SendProjection::ExistingOnly);
        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("existing-only projection should use the committed transport");

        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(sends.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn recovery_exhaustion_event_retires_cached_transport_and_pending_rpc() {
        let target = test_actr_id(2);
        let lifecycle = crate::transport::WebRtcTransportLifecycle {
            peer_id: target.clone(),
            controller_lifecycle_id: 11,
            transport_epoch: 4,
        };
        let close_count = Arc::new(AtomicUsize::new(0));
        let builds = Arc::new(AtomicUsize::new(0));
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(LifecycleWireBuilder {
                wire: Arc::new(LifecycleWebRtcWire {
                    lifecycle: lifecycle.clone(),
                    close_count: close_count.clone(),
                }),
                builds: builds.clone(),
            }),
        ));
        let manager = PeerGate::empty_manager_for_test();
        let pending_requests: PendingRequestsMap = Arc::new(RpcCorrelation::new());
        let gate =
            PeerGate::with_rtc_manager(transport.clone(), manager.clone(), pending_requests, None);

        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("seed transport send");
        let dest = Dest::peer(target.clone());
        assert!(transport.has_dest(&dest).await);
        let pending = gate
            .register_pending_for_test("terminal-pending", target.clone())
            .await;
        // Flip to Submitted, the phase whose requests the terminal cleanup
        // releases (an AwaitingSend entry stays with its send task — see the
        // twin assertion after the retirement below).
        assert!(
            gate.pending_requests
                .mark_submitted("terminal-pending", None),
            "test seed must flip the pending entry to Submitted"
        );
        let awaiting = gate
            .register_pending_for_test("terminal-awaiting", target.clone())
            .await;

        manager.publish_peer_transport_retired_for_test(
            crate::wire::webrtc::rtc::status::PeerTransportRetirement {
                lifecycle: lifecycle.clone(),
                reason: actr_framework::WebRtcUnavailableReason::RecoveryExhausted,
            },
        );

        let pending_result = timeout(
            crate::timer::ids::PEER_REQUEST_DEADLINE,
            Duration::from_secs(1),
            pending,
        )
        .await
        .expect("terminal cleanup must wake pending RPC")
        .expect("pending sender must resolve");
        // Submitted entries on a retired transport are released with
        // terminal uncertainty (never a retryable error that could replay a
        // possibly-delivered request); AwaitingSend entries stay with their
        // own send tasks.
        assert!(matches!(
            pending_result,
            Err(ActrError::DeliveryUncertain { .. })
        ));
        // The AwaitingSend twin must NOT have been released: its physical
        // send may still commit, so a wakeup here could combine caller retry
        // with the original delivery.
        assert!(
            crate::timer::timeout(
                crate::timer::ids::PEER_TRANSPORT_HEALTH,
                Duration::from_millis(50),
                awaiting,
            )
            .await
            .is_err(),
            "AwaitingSend entries must not be released by terminal retirement"
        );
        timeout(
            crate::timer::ids::PEER_TRANSPORT_HEALTH,
            Duration::from_secs(1),
            async {
                while transport.has_dest(&dest).await || transport.is_closing(&dest).await {
                    tokio::task::yield_now().await;
                }
            },
        )
        .await
        .expect("terminal cleanup must evict the cached destination");
        assert_eq!(
            close_count.load(Ordering::SeqCst),
            0,
            "terminal event cleanup must not recursively close its Controller wire"
        );

        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("next send must build a fresh destination flight");
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn policy_tightening_between_preflight_and_send_prevents_build() {
        let (gate, _transport, projection_tx, builds, sends) =
            gate_with_projection(SendProjection::Normal);
        let target = test_actr_id(2);
        let dest = PeerGate::actr_id_to_dest(&target);
        let admission = gate
            .preflight_send(&target, &dest, PayloadType::RpcReliable)
            .await
            .expect("normal preflight should admit");

        projection_tx.send_replace(SendProjection::ExistingOnly);
        let error = gate
            .send_with_retry(&dest, PayloadType::RpcReliable, b"payload", admission)
            .await
            .expect_err("send must re-read a tighter projection");

        assert!(matches!(error, ActrError::ConnectionNotReady(_)));
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn admitted_existing_only_operation_cannot_upgrade_after_policy_relaxes() {
        let (gate, _transport, projection_tx, builds, sends) =
            gate_with_projection(SendProjection::ExistingOnly);
        let target = test_actr_id(2);
        let dest = PeerGate::actr_id_to_dest(&target);
        let admission = gate
            .preflight_send(&target, &dest, PayloadType::RpcReliable)
            .await
            .expect("existing-only preflight should admit committed-work attempts");

        projection_tx.send_replace(SendProjection::Normal);
        let error = gate
            .send_with_retry(&dest, PayloadType::RpcReliable, b"payload", admission)
            .await
            .expect_err("an admitted operation must retain its strictest projection");

        assert!(matches!(error, ActrError::ConnectionNotReady(_)));
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_shot_send_refused_below_min_slice_boundary() {
        // Boundary pin for MIN_ONE_SHOT_SEND_SLICE (25ms): when route
        // readiness completes with 0-24ms of the budget left, a one-shot
        // Tell must refuse BEFORE any lane write (retryable TimedOut), so a
        // route clearing at the deadline edge cannot commit bytes whose
        // mid-write expiry would surface as terminal DeliveryUncertain.
        let (gate, _transport, projection_tx, _builds, sends) =
            gate_with_projection(SendProjection::Blocked);
        let target = test_actr_id(2);

        // Deterministic below-floor flip: instead of racing a wall-clock
        // 190ms sleep against the 200ms budget (scheduling jitter could move
        // the flip across the floor), the projection clears only once the
        // OBSERVED remaining budget is at most 10ms — firmly below the 25ms
        // floor on every schedule, and never before the wait has parked.
        let start = tokio::time::Instant::now();
        let budget = Duration::from_millis(200);
        let flip_at = start + budget - Duration::from_millis(10);
        tokio::spawn(async move {
            while tokio::time::Instant::now() < flip_at {
                tokio::task::yield_now().await;
            }
            projection_tx.send_replace(SendProjection::Normal);
        });

        let error = gate
            .send_tell_with_type_until(
                &target,
                PayloadType::RpcReliable,
                RpcEnvelope::default(),
                RpcDeadline::from_duration(budget),
            )
            .await
            .expect_err("a below-floor residual slice must refuse pre-send");

        assert!(matches!(error, ActrError::TimedOut), "got {error:?}");
        assert!(error.is_retryable(), "the refusal must stay retryable");
        assert_eq!(
            sends.load(Ordering::SeqCst),
            0,
            "no lane write may happen below the one-shot admission floor"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_admits_usable_residual_budget_after_route_wait() {
        let (gate, _transport, projection_tx, _builds, sends) =
            gate_with_projection(SendProjection::Blocked);
        let target = test_actr_id(2);

        // The projection clears only after most of the 200ms budget is gone.
        // There is deliberately no proportional admission floor for requests:
        // the ~20ms residual budget is usable, the request is committed, and
        // the deadline reports uncertain delivery when no response arrives.
        tokio::spawn(async move {
            crate::timer::sleep(
                crate::timer::ids::PEER_TEST_EVENT_DELAY,
                Duration::from_millis(180),
            )
            .await;
            projection_tx.send_replace(SendProjection::Normal);
        });

        let envelope = RpcEnvelope {
            request_id: "admission-floor".to_string(),
            timeout_ms: 200,
            ..Default::default()
        };
        let error = gate
            .send_request_with_type_until(
                &target,
                PayloadType::RpcReliable,
                envelope,
                RpcDeadline::from_duration(Duration::from_millis(200)),
            )
            .await
            .expect_err("the response wait still races the residual budget");

        assert!(
            matches!(&error, ActrError::DeliveryUncertain { operation_id, .. }
                if operation_id == "admission-floor"),
            "got {error:?}"
        );
        assert!(!error.is_retryable());
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "the usable residual budget must commit the request — refusing it would reject usable budgets solely because readiness consumed half of the total"
        );
        assert_eq!(
            gate.pending_count().await,
            0,
            "the expired request must leave no pending entry"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reliable_route_wait_rechecks_projection_after_wake() {
        let (gate, _transport, projection_tx, _builds, _sends) =
            gate_with_projection(SendProjection::Blocked);
        let gate = Arc::new(gate);
        let target = test_actr_id(2);
        let dest = PeerGate::actr_id_to_dest(&target);
        let waiter = {
            let gate = Arc::clone(&gate);
            let deadline = RpcDeadline::from_duration(Duration::from_secs(1));
            tokio::spawn(async move {
                gate.wait_until_route_ready(&target, &dest, PayloadType::RpcReliable, deadline, 0)
                    .await
            })
        };

        tokio::task::yield_now().await;
        projection_tx.send_replace(SendProjection::Normal);
        let admission = waiter
            .await
            .expect("route waiter must not panic")
            .expect("normal projection should admit the route");
        assert_eq!(admission, SendAdmission::Normal);
    }

    #[cfg(feature = "test-utils")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn route_waiter_submits_one_business_recovery_hint_per_waiter() {
        use crate::wire::webrtc::rtc::manager::RtcConnectionManager;

        let (signaling_tx, _signaling_rx) = tokio::sync::mpsc::channel(16);
        let manager = Arc::new(RtcConnectionManager::new(
            Arc::new(NoopSessionFactory),
            signaling_tx,
        ));
        manager.supervisor().set_signaling_generation(Some(0));

        let target = test_actr_id(3);
        let handle = manager.ensure_controller(target.clone()).await;
        handle.connect().await.expect("connect command");
        tokio::task::yield_now().await;
        assert_eq!(
            handle.snapshot().status,
            actr_framework::WebRtcPeerStatus::Connecting
        );

        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(CountingSuccessfulWireBuilder {
                builds: Arc::new(AtomicUsize::new(0)),
                sends: Arc::new(AtomicUsize::new(0)),
            }),
        ));
        let gate = PeerGate::with_rtc_manager(
            transport,
            manager.clone(),
            Arc::new(RpcCorrelation::new()),
            None,
        );
        let deadline = RpcDeadline::from_duration(Duration::from_millis(100));

        // Exercise the caller-owned deadline through the real RPC entry. The
        // private readiness helper intentionally relies on this outer budget.
        let result = gate
            .send_request_with_type_until(
                &target,
                PayloadType::RpcReliable,
                RpcEnvelope {
                    request_id: "default-projection-wait".to_owned(),
                    ..Default::default()
                },
                deadline,
            )
            .await;
        assert_eq!(gate.pending_count().await, 0);
        assert!(
            matches!(result, Err(ActrError::TimedOut)),
            "the default projection must keep waiting until the caller deadline: {result:?}"
        );
        assert_eq!(
            handle.business_recovery_hint_attempts(),
            1,
            "unrelated readiness wakes must not amplify mailbox hints"
        );

        manager.close_all().await;
    }

    #[tokio::test]
    async fn closed_supervisor_projection_rejects_a_waiting_request_before_send() {
        let (gate, _transport, projection_tx, builds, sends) =
            gate_with_projection(SendProjection::Blocked);
        drop(projection_tx);
        let result = gate
            .send_request_with_type(
                &test_actr_id(2),
                PayloadType::RpcReliable,
                RpcEnvelope {
                    request_id: "closed-supervisor".to_owned(),
                    timeout_ms: 1_000,
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(result, Err(ActrError::ConnectionNotReady(_))));
        assert_eq!(gate.pending_count().await, 0);
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn generation_invalidation_keeps_unsubmitted_rpc_and_fails_matching_submitted_rpc() {
        let (gate, _transport, _projection_tx, _builds, _sends) =
            gate_with_projection(SendProjection::Normal);
        let peer = test_actr_id(2);
        let manager = gate.rtc_manager.clone();

        let awaiting = gate
            .pending_requests
            .register("awaiting-generation-replacement", peer.clone());
        let submitted = gate
            .pending_requests
            .register("submitted-old-generation", peer.clone());
        assert!(gate.pending_requests.mark_submitted(
            "submitted-old-generation",
            Some(WireIdentity::WebRtc {
                peer_id: peer.clone(),
                session_id: 7,
            }),
        ));

        manager.publish_peer_generation_invalidated_for_test(peer.clone(), 7);

        let submitted_error = timeout(
            crate::timer::ids::PEER_REQUEST_DEADLINE,
            Duration::from_secs(1),
            submitted.recv(),
        )
        .await
        .expect("generation invalidation must wake submitted RPC")
        .expect_err("submitted RPC must receive an error");
        assert!(matches!(
            submitted_error,
            ActrError::DeliveryUncertain { operation_id, .. }
                if operation_id == "submitted-old-generation"
        ));

        // The replacement event must not remove an operation that has not
        // reached a concrete lane. Its send task can therefore continue on
        // the replacement generation without producing an orphan response.
        assert_eq!(gate.pending_requests.len(), 1);
        drop(awaiting);
        assert_eq!(gate.pending_requests.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submitted_call_without_response_is_delivery_uncertain() {
        let peer = test_actr_id(2);
        let sends = Arc::new(AtomicUsize::new(0));
        let session_id = 17;
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(ReadyWebRtcCallWireBuilder {
                wire: Arc::new(ReadyWebRtcCallWire {
                    lane: Arc::new(SuccessfulLane {
                        sends: sends.clone(),
                    }),
                    peer_id: peer.clone(),
                    session_id,
                }),
            }),
        ));
        let manager = PeerGate::empty_manager_for_test();
        let pending_requests: PendingRequestsMap = Arc::new(RpcCorrelation::new());
        let gate = Arc::new(PeerGate::with_rtc_manager(
            transport,
            manager.clone(),
            pending_requests,
            None,
        ));
        let request_id = "submitted-call-without-response";

        // The local wire accepts the Call, but no Response is ever injected.
        // A generation replacement must resolve the waiting Call as uncertain
        // instead of allowing a timeout/retry to replay the payload.
        let request = {
            let gate = Arc::clone(&gate);
            let peer = peer.clone();
            tokio::spawn(async move {
                gate.send_request_with_type(
                    &peer,
                    PayloadType::RpcReliable,
                    RpcEnvelope {
                        request_id: request_id.to_string(),
                        route_key: "test.echo".to_string(),
                        timeout_ms: 5_000,
                        ..Default::default()
                    },
                )
                .await
            })
        };

        let send_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while sends.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < send_deadline,
                "Call was never submitted to the local WebRTC wire"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(sends.load(Ordering::SeqCst), 1);

        // Publishing more than once closes the small scheduling window between
        // the lane returning and `mark_submitted`; only the first matching event
        // can complete the pending Call, and no retry is ever started.
        for _ in 0..32 {
            manager.publish_peer_generation_invalidated_for_test(peer.clone(), session_id);
            tokio::task::yield_now().await;
            if request.is_finished() {
                break;
            }
        }

        let error = crate::timer::timeout(
            crate::timer::ids::PEER_REQUEST_DEADLINE,
            Duration::from_secs(1),
            request,
        )
        .await
        .expect("submitted Call must resolve when its generation is replaced")
        .expect("Call task must not panic")
        .expect_err("a Call without a Response must return an error");
        assert!(matches!(
            &error,
            ActrError::DeliveryUncertain { operation_id, .. }
                if operation_id == request_id
        ));
        assert!(!error.is_retryable());
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(gate.pending_requests.len(), 0);
    }

    #[test]
    fn waiter_budget_enforces_peer_cap_and_releases_raii() {
        let budget = Arc::new(WaiterBudget::default());
        let peer = test_actr_id(7);
        let mut guards = Vec::new();
        for _ in 0..MAX_PEER_WAITERS {
            guards.push(
                budget
                    .try_acquire(&peer, WaiterClass::Rpc, 1)
                    .expect("peer waiter cap should admit its configured limit"),
            );
        }
        assert!(budget.try_acquire(&peer, WaiterClass::Rpc, 1).is_none());
        assert_eq!(budget.snapshot().0, MAX_PEER_WAITERS);

        drop(guards);
        assert_eq!(budget.snapshot(), (0, 0, 0, 0));
        assert!(budget.try_acquire(&peer, WaiterClass::Rpc, 1).is_some());
    }

    #[test]
    fn waiter_budget_enforces_global_cap() {
        let budget = Arc::new(WaiterBudget::default());
        let mut guards = Vec::with_capacity(MAX_GLOBAL_WAITERS);
        // Mix classes so neither per-class cap fires before the global one:
        // 224 Rpc (the class cap) + 32 Stream = 256 = the global cap.
        for serial in 0..MAX_RPC_WAITERS {
            let peer = test_actr_id(serial as u64);
            guards.push(
                budget
                    .try_acquire(&peer, WaiterClass::Rpc, 1)
                    .unwrap_or_else(|| panic!("global cap should admit rpc waiter {serial}")),
            );
        }
        for serial in 0..MIN_STREAM_WAITERS {
            let peer = test_actr_id((serial + 10_000) as u64);
            guards.push(
                budget
                    .try_acquire(&peer, WaiterClass::Stream, 1)
                    .unwrap_or_else(|| panic!("global cap should admit stream waiter {serial}")),
            );
        }
        assert!(
            budget
                .try_acquire(&test_actr_id(9_999), WaiterClass::Stream, 1)
                .is_none(),
            "the 257th waiter must be rejected by the global cap"
        );
        drop(guards);
        assert_eq!(budget.snapshot().0, 0);
    }

    #[test]
    fn waiter_budget_reserves_per_class_capacity() {
        let budget = Arc::new(WaiterBudget::default());
        let mut rpc_guards = Vec::with_capacity(MAX_RPC_WAITERS);
        // MAX_RPC_WAITERS = MAX_GLOBAL_WAITERS - MIN_STREAM_WAITERS: filling
        // the Rpc class leaves exactly the reserved Stream slots.
        for serial in 0..MAX_RPC_WAITERS {
            rpc_guards.push(
                budget
                    .try_acquire(&test_actr_id(serial as u64), WaiterClass::Rpc, 1)
                    .unwrap_or_else(|| panic!("rpc class cap should admit waiter {serial}")),
            );
        }
        assert!(
            budget
                .try_acquire(&test_actr_id(9_999), WaiterClass::Rpc, 1)
                .is_none(),
            "an exhausted Rpc class must reject a further Rpc waiter"
        );
        let reserved_stream = budget
            .try_acquire(&test_actr_id(8_888), WaiterClass::Stream, 1)
            .expect("the reserved Stream capacity must remain available");
        drop(rpc_guards);
        drop(reserved_stream);
        assert_eq!(budget.snapshot(), (0, 0, 0, 0));
    }

    #[test]
    fn waiter_budget_enforces_byte_ceilings() {
        let budget = Arc::new(WaiterBudget::default());
        let peer = test_actr_id(7);

        // A single payload larger than the per-peer ceiling is refused.
        assert!(
            budget
                .try_acquire(&peer, WaiterClass::Stream, MAX_PEER_WAITER_BYTES + 1)
                .is_none(),
            "an over-ceiling payload must never be retained"
        );

        // Two payloads whose sum exceeds the per-peer ceiling are refused.
        let first = budget
            .try_acquire(&peer, WaiterClass::Stream, MAX_PEER_WAITER_BYTES - 1)
            .expect("a payload just under the per-peer ceiling fits");
        assert!(
            budget.try_acquire(&peer, WaiterClass::Stream, 2).is_none(),
            "the per-peer byte ceiling must reject the second retained payload"
        );
        drop(first);

        // Distinct peers sharing the global byte ceiling.
        let mut guards = Vec::new();
        for serial in 0..(MAX_GLOBAL_WAITER_BYTES / MAX_PEER_WAITER_BYTES) {
            let peer = test_actr_id(serial as u64);
            guards.push(
                budget
                    .try_acquire(&peer, WaiterClass::Stream, MAX_PEER_WAITER_BYTES)
                    .unwrap_or_else(|| panic!("global byte ceiling should admit peer {serial}")),
            );
        }
        assert!(
            budget
                .try_acquire(&test_actr_id(9_999), WaiterClass::Stream, 1)
                .is_none(),
            "the global byte ceiling must reject further retained payloads"
        );
        drop(guards);
        assert_eq!(budget.snapshot(), (0, 0, 0, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn route_waiter_exhaustion_fails_fast_from_public_send_path() {
        let (gate, _transport, projection_tx, _builds, sends) =
            gate_with_projection(SendProjection::Blocked);
        let gate = Arc::new(gate);
        let target = test_actr_id(3);

        let mut requests = Vec::new();
        for _ in 0..MAX_PEER_WAITERS {
            let gate = Arc::clone(&gate);
            let target = target.clone();
            requests.push(tokio::spawn(async move {
                gate.send_tell_with_type_until(
                    &target,
                    PayloadType::RpcReliable,
                    RpcEnvelope {
                        request_id: "exhaustion".to_string(),
                        ..RpcEnvelope::default()
                    },
                    RpcDeadline::from_duration(Duration::from_secs(5)),
                )
                .await
            }));
        }

        // Wait until every waiter is registered before overflowing.
        let register_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while gate.waiter_budget.snapshot().0 < MAX_PEER_WAITERS {
            assert!(
                tokio::time::Instant::now() < register_deadline,
                "waiters never registered"
            );
            crate::timer::sleep(
                crate::timer::ids::PEER_TEST_EVENT_DELAY,
                Duration::from_millis(5),
            )
            .await;
        }

        let overflow = gate
            .send_tell_with_type_until(
                &target,
                PayloadType::RpcReliable,
                RpcEnvelope {
                    request_id: "overflow".to_string(),
                    ..RpcEnvelope::default()
                },
                RpcDeadline::from_duration(Duration::from_secs(5)),
            )
            .await;
        match overflow {
            Err(ActrError::Unavailable(message)) => assert!(
                message.contains("outbound readiness waiter capacity exhausted"),
                "unexpected exhaustion diagnostic: {message}"
            ),
            other => panic!("the overflowing waiter must fail fast, got {other:?}"),
        }

        // Release: clearing the projection admits every parked waiter and
        // the RAII guards return the budget.
        projection_tx.send_replace(SendProjection::Normal);
        for request in requests {
            request
                .await
                .expect("waiter task must not panic")
                .expect("admitted waiter should submit its tell");
        }
        assert_eq!(sends.load(Ordering::SeqCst), MAX_PEER_WAITERS);
        assert_eq!(
            gate.waiter_budget.snapshot(),
            (0, 0, 0, 0),
            "all waiter budget must be released after completion"
        );
    }

    #[tokio::test]
    async fn route_waiter_wakes_on_destination_materialization_signal() {
        let (gate, transport, _projection_tx, _builds, _sends) =
            gate_with_projection(SendProjection::Normal);
        let target = test_actr_id(4);
        let dest = PeerGate::actr_id_to_dest(&target);
        let _gate = gate;

        // The parked-waiter scenario the lifecycle channel exists for: the
        // destination does not exist yet, so `watch_ready_for` yields no
        // ready-set and only the destination lifecycle signal can report its
        // materialization (e.g. a WebSocket fallback committed elsewhere).
        assert!(transport.watch_ready_for(&dest).await.is_none());
        let mut dest_state = transport.watch_dest_state();

        transport
            .get_or_create_transport(&dest)
            .await
            .expect("destination transport should materialize");

        dest_state
            .changed()
            .await
            .expect("destination materialization must be observable");
        assert!(
            transport.watch_ready_for(&dest).await.is_some(),
            "after the wake the waiter can acquire the ready-set it lacked"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tell_waiter_retains_full_envelope_bytes() {
        let (gate, _transport, projection_tx, _builds, _sends) =
            gate_with_projection(SendProjection::Blocked);
        let gate = Arc::new(gate);
        let target = test_actr_id(6);

        let request = {
            let gate = Arc::clone(&gate);
            let target = target.clone();
            tokio::spawn(async move {
                gate.send_tell_with_type_until(
                    &target,
                    PayloadType::RpcReliable,
                    RpcEnvelope {
                        request_id: "meta-heavy-tell".to_string(),
                        payload: Some(Bytes::from_static(b"abcd")),
                        metadata: vec![actr_protocol::MetadataEntry {
                            key: "trace.baggage".to_string(),
                            value: "v".repeat(4096),
                        }],
                        ..Default::default()
                    },
                    RpcDeadline::from_duration(Duration::from_secs(5)),
                )
                .await
            })
        };

        let registered = tokio::time::Instant::now() + Duration::from_secs(5);
        while gate.waiter_budget.snapshot().0 < 1 {
            assert!(
                tokio::time::Instant::now() < registered,
                "waiter never registered"
            );
            crate::timer::sleep(
                crate::timer::ids::PEER_TEST_EVENT_DELAY,
                Duration::from_millis(5),
            )
            .await;
        }

        let retained = gate.waiter_budget.snapshot().1;
        assert!(
            retained > 4096 + "abcd".len(),
            "the waiter must retain the serialized envelope (payload + metadata), got {retained}"
        );

        projection_tx.send_replace(SendProjection::Normal);
        request
            .await
            .expect("tell task must not panic")
            .expect("tell should submit after the route becomes ready");
        assert_eq!(
            gate.waiter_budget.snapshot(),
            (0, 0, 0, 0),
            "retained envelope bytes must be released after admission"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tell_waits_for_route_then_submits_once() {
        let (gate, _transport, projection_tx, _builds, sends) =
            gate_with_projection(SendProjection::Blocked);
        let gate = Arc::new(gate);
        let target = test_actr_id(2);
        let dispatch_id = Arc::new(std::sync::OnceLock::new());
        let request = {
            let gate = Arc::clone(&gate);
            let dispatch_id = Arc::clone(&dispatch_id);
            tokio::spawn(async move {
                gate.send_scoped_tell_with_type_until(
                    &target,
                    PayloadType::RpcReliable,
                    RpcEnvelope {
                        request_id: "waited-tell".to_string(),
                        ..RpcEnvelope::default()
                    },
                    RpcDeadline::from_duration(Duration::from_secs(1)),
                    Some(&dispatch_id),
                )
                .await
            })
        };

        tokio::task::yield_now().await;
        assert!(
            !request.is_finished(),
            "Tell should wait while sends are blocked"
        );
        assert!(dispatch_id.get().is_none());
        projection_tx.send_replace(SendProjection::Normal);

        request
            .await
            .expect("Tell task must not panic")
            .expect("Tell should submit after the route becomes ready");
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(dispatch_id.get().map(String::as_str), Some("waited-tell"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_reliable_waits_for_route_before_sending() {
        let (gate, _transport, projection_tx, _builds, sends) =
            gate_with_projection(SendProjection::Blocked);
        let gate = Arc::new(gate);
        let target = test_actr_id(2);
        let request = {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                gate.send_data_chunk_until(
                    &target,
                    PayloadType::StreamReliable,
                    "waited-stream",
                    Bytes::from_static(b"chunk"),
                    RpcDeadline::from_duration(Duration::from_secs(1)),
                    "waited-stream-operation",
                )
                .await
            })
        };

        tokio::task::yield_now().await;
        assert!(
            !request.is_finished(),
            "StreamReliable should wait while blocked"
        );
        projection_tx.send_replace(SendProjection::Normal);

        request
            .await
            .expect("DataStream task must not panic")
            .expect("StreamReliable should send after route readiness");
        assert_eq!(sends.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_with_type_reports_uncertain_before_reliable_retry_backoff() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(RetryFailingWireBuilder {
                attempts: attempts.clone(),
            }),
        ));
        let gate = PeerGate::for_test(transport);
        let target = test_actr_id(2);

        let err = gate
            .send_message_with_type_inner(
                &target,
                PayloadType::RpcReliable,
                envelope_with_direction(None),
                Some(Duration::from_millis(250)),
            )
            .await
            .unwrap_err();

        assert!(matches!(
            &err,
            ActrError::DeliveryUncertain { operation_id, .. } if operation_id == "req-direction"
        ));
        assert!(!err.is_retryable());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tell_submits_at_most_once_when_delivery_is_uncertain() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(RetryFailingWireBuilder {
                attempts: attempts.clone(),
            }),
        ));
        let gate = PeerGate::for_test(transport);
        let target = test_actr_id(2);
        let envelope = RpcEnvelope {
            request_id: "tell-once".to_string(),
            ..envelope_with_direction(None)
        };

        let error = gate
            .send_tell_with_type_until(
                &target,
                PayloadType::RpcReliable,
                envelope,
                RpcDeadline::from_duration(Duration::from_secs(1)),
            )
            .await
            .expect_err("an uncertain send must surface an error");

        assert!(matches!(
            error,
            ActrError::DeliveryUncertain { operation_id, .. } if operation_id == "tell-once"
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[derive(Debug)]
    struct PendingLane;

    #[async_trait]
    impl DataLane for PendingLane {
        async fn send(&self, _data: bytes::Bytes) -> NetworkResult<()> {
            std::future::pending::<NetworkResult<()>>().await
        }

        fn lane_type(&self) -> &'static str {
            "pending"
        }
    }

    #[derive(Debug)]
    struct PendingWebSocketWire;

    #[async_trait]
    impl WireHandle for PendingWebSocketWire {
        fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
            crate::transport::SecureChannelState::Verified
        }
        fn verified_peer_context(
            &self,
        ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
            Some(std::sync::Arc::new(
                crate::transport::secure_channel::test_context(1),
            ))
        }
        fn connection_type(&self) -> ConnType {
            ConnType::WebSocket
        }

        fn priority(&self) -> u8 {
            1
        }

        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn close(&self) -> NetworkResult<()> {
            Ok(())
        }

        async fn get_lane(&self, _payload_type: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
            Ok(Arc::new(PendingLane))
        }
    }

    struct PendingWireBuilder;

    #[async_trait]
    impl WireBuilder for PendingWireBuilder {
        async fn create_connections(
            &self,
            _dest: &Dest,
        ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
            Ok(vec![Arc::new(PendingWebSocketWire)])
        }
    }

    #[tokio::test(start_paused = true)]
    async fn call_deadline_mid_write_is_delivery_uncertain() {
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(PendingWireBuilder),
        ));
        let gate = PeerGate::for_test(transport.clone());
        let request_id = "call-write-deadline";
        let error = gate
            .send_request_with_type(
                &test_actr_id(2),
                PayloadType::RpcReliable,
                RpcEnvelope {
                    request_id: request_id.to_string(),
                    timeout_ms: 100,
                    ..Default::default()
                },
            )
            .await
            .expect_err("an in-flight lane write must expire as uncertain");

        assert!(matches!(
            &error,
            ActrError::DeliveryUncertain { operation_id, .. } if operation_id == request_id
        ));
        assert!(!error.is_retryable());
        assert_eq!(gate.pending_requests.len(), 0);
        tokio::task::yield_now().await;
        assert_eq!(transport.dest_count().await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn call_deadline_before_write_is_timed_out() {
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(LanelessPendingWireBuilder),
        ));
        let gate = PeerGate::for_test(transport.clone());
        let error = gate
            .send_request_with_type(
                &test_actr_id(2),
                PayloadType::RpcReliable,
                RpcEnvelope {
                    request_id: "call-lane-deadline".to_string(),
                    timeout_ms: 100,
                    ..Default::default()
                },
            )
            .await
            .expect_err("lane acquisition must be bounded by the Call deadline");

        assert!(matches!(error, ActrError::TimedOut), "got {error:?}");
        assert_eq!(gate.pending_requests.len(), 0);
        tokio::task::yield_now().await;
        assert_eq!(transport.dest_count().await, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tell_timeout_mid_write_is_delivery_uncertain() {
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(PendingWireBuilder),
        ));
        let gate = PeerGate::for_test(transport);
        let target = test_actr_id(2);
        let envelope = RpcEnvelope {
            request_id: "tell-timeout".to_string(),
            ..envelope_with_direction(None)
        };

        let dispatch_id = std::sync::OnceLock::new();
        let err = gate
            .send_scoped_tell_with_type_until(
                &target,
                PayloadType::RpcReliable,
                envelope,
                RpcDeadline::from_duration(Duration::from_millis(250)),
                Some(&dispatch_id),
            )
            .await
            .unwrap_err();

        // Tell is one-shot: once the lane write was entered, a deadline must
        // not be reported as a retryable timeout that could replay the
        // payload. The operation ID remains caller-correlatable. This pins
        // the PUBLIC Tell classification (write_in_flight overriding an
        // earlier completed attempt), complementing the data-chunk cell test.
        assert!(
            matches!(
                &err,
                ActrError::DeliveryUncertain { operation_id, .. }
                    if operation_id == "tell-timeout"
            ),
            "got {err:?}"
        );
        assert!(!err.is_retryable());
        assert_eq!(dispatch_id.get().map(String::as_str), Some("tell-timeout"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_data_chunk_timeout_mid_write_is_delivery_uncertain() {
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(PendingWireBuilder),
        ));
        let gate = PeerGate::for_test(transport);
        let target = test_actr_id(2);
        let chunk = actr_protocol::DataChunk {
            stream_id: "stream-1".to_string(),
            sequence: 4,
            payload: Bytes::from_static(b"chunk"),
            metadata: vec![],
            timestamp_ms: None,
        };

        let err = gate
            .send_data_chunk_with_timeout(
                &target,
                PayloadType::StreamReliable,
                "stream-1",
                Bytes::from(chunk.encode_to_vec()),
                Duration::from_millis(250),
                "stream-1#4",
            )
            .await
            .unwrap_err();

        // The deadline cancelled the send while a lane write was in flight.
        // Bytes may already have entered the transport and the data-chunk
        // path has no dedup, so the failure must be terminal and correlate to
        // the caller-visible stream + sequence identity — never a retryable
        // TimedOut that an auto-retry would turn into a duplicate delivery.
        assert!(
            matches!(
                &err,
                ActrError::DeliveryUncertain { operation_id, .. } if operation_id == "stream-1#4"
            ),
            "got {err:?}"
        );
        assert!(!err.is_retryable());
    }

    #[derive(Debug)]
    struct LanelessPendingWire;

    #[async_trait]
    impl WireHandle for LanelessPendingWire {
        fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
            crate::transport::SecureChannelState::Verified
        }
        fn verified_peer_context(
            &self,
        ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
            Some(std::sync::Arc::new(
                crate::transport::secure_channel::test_context(1),
            ))
        }
        fn connection_type(&self) -> ConnType {
            ConnType::WebSocket
        }

        fn priority(&self) -> u8 {
            1
        }

        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn close(&self) -> NetworkResult<()> {
            Ok(())
        }

        async fn get_lane(&self, _payload_type: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
            std::future::pending().await
        }
    }

    struct LanelessPendingWireBuilder;

    #[async_trait]
    impl WireBuilder for LanelessPendingWireBuilder {
        async fn create_connections(
            &self,
            _dest: &Dest,
        ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
            Ok(vec![Arc::new(LanelessPendingWire)])
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_data_chunk_timeout_before_write_is_timed_out() {
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(LanelessPendingWireBuilder),
        ));
        let gate = PeerGate::for_test(transport);
        let target = test_actr_id(2);

        let err = gate
            .send_data_chunk_with_timeout(
                &target,
                PayloadType::StreamReliable,
                "stream-1",
                Bytes::from_static(b"chunk"),
                Duration::from_millis(250),
                "stream-1",
            )
            .await
            .unwrap_err();

        // The deadline fired before any lane write was approached (lane
        // acquisition never resolved), so nothing can have entered a
        // transport: the caller may safely retry.
        assert!(matches!(err, ActrError::TimedOut), "got {err:?}");
    }
    /// #390: dropping the `send_request` future (Kotlin coroutine cancel =
    /// Rust future drop) must synchronously remove its pending entry instead
    /// of leaking it until the timeout deadline.
    #[tokio::test]
    async fn dropping_send_request_future_removes_pending_entry() {
        let target = test_actr_id(2);
        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(CountingSuccessfulWireBuilder {
                builds: Arc::new(AtomicUsize::new(0)),
                sends: Arc::new(AtomicUsize::new(0)),
            }),
        ));
        let pending_requests: PendingRequestsMap = Arc::new(RpcCorrelation::new());
        let (_projection_tx, projection_rx) = watch::channel(SendProjection::Normal);
        let gate = Arc::new(PeerGate::with_rtc_manager(
            transport,
            PeerGate::empty_manager_for_test(),
            pending_requests.clone(),
            Some(projection_rx),
        ));

        let envelope = RpcEnvelope {
            request_id: "dropped-caller".to_string(),
            timeout_ms: 30_000,
            ..Default::default()
        };

        // The wire send succeeds but no response ever arrives; the caller
        // abandons the wait while the request is pending.
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let gate_for_task = gate.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = cancel_rx => {}
                res = gate_for_task.send_request_with_type(
                    &target,
                    PayloadType::RpcReliable,
                    envelope,
                ) => {
                    panic!("no response exists; the request must not complete, got {res:?}")
                }
            }
        });

        let register_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while pending_requests.len() == 0 {
            assert!(
                tokio::time::Instant::now() < register_deadline,
                "request must register before the caller cancels"
            );
            crate::timer::sleep(
                crate::timer::ids::PEER_REQUEST_DEADLINE,
                Duration::from_millis(10),
            )
            .await;
        }

        cancel_tx.send(()).expect("task still running");
        crate::timer::timeout(
            crate::timer::ids::PEER_REQUEST_DEADLINE,
            Duration::from_secs(5),
            task,
        )
        .await
        .expect("select task must finish after cancel")
        .expect("task must not panic");

        assert_eq!(
            pending_requests.len(),
            0,
            "PendingRpc RAII must drop the entry with the request future"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_sendable_controller_with_ready_websocket_fallback_admits() {
        use crate::transport::ConnType;

        // A controller created against the no-op session factory never
        // connects, so its snapshot stays non-sendable. Together with a
        // destination whose WebSocket lane is ready, the RTC preflight must
        // still admit a reliable send — the peer is reachable through the
        // fallback wire, so the send is delivered instead of rejected.
        let ws_sends = Arc::new(AtomicUsize::new(0));
        let target = test_actr_id(2);

        #[derive(Debug)]
        struct ReadyWsLane {
            sends: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl DataLane for ReadyWsLane {
            async fn send(&self, _data: bytes::Bytes) -> NetworkResult<()> {
                self.sends.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }

            fn lane_type(&self) -> &'static str {
                "ready-ws-test"
            }
        }

        #[derive(Debug)]
        struct ReadyWsWire {
            lane: Arc<ReadyWsLane>,
        }

        #[async_trait]
        impl WireHandle for ReadyWsWire {
            fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
                crate::transport::SecureChannelState::Verified
            }
            fn verified_peer_context(
                &self,
            ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
                Some(std::sync::Arc::new(
                    crate::transport::secure_channel::test_context(1),
                ))
            }
            fn connection_type(&self) -> ConnType {
                ConnType::WebSocket
            }

            fn priority(&self) -> u8 {
                1
            }

            async fn connect(&self) -> NetworkResult<()> {
                Ok(())
            }

            fn is_connected(&self) -> bool {
                true
            }

            async fn close(&self) -> NetworkResult<()> {
                Ok(())
            }

            async fn get_lane(&self, _t: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
                Ok(self.lane.clone())
            }
        }

        #[derive(Debug)]
        struct ReadyWsWireBuilder {
            wire: Arc<ReadyWsWire>,
        }

        #[async_trait]
        impl WireBuilder for ReadyWsWireBuilder {
            async fn create_connections(
                &self,
                _dest: &Dest,
            ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
                Ok(vec![self.wire.clone()])
            }
        }

        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(ReadyWsWireBuilder {
                wire: Arc::new(ReadyWsWire {
                    lane: Arc::new(ReadyWsLane {
                        sends: ws_sends.clone(),
                    }),
                }),
            }),
        ));
        let manager = PeerGate::empty_manager_for_test();
        let pending_requests: PendingRequestsMap = Arc::new(RpcCorrelation::new());
        let gate =
            PeerGate::with_rtc_manager(transport.clone(), manager.clone(), pending_requests, None);

        // Force a non-sendable controller for the target: it exists, but the
        // no-op factory never completes a session, so `sendable` is false.
        let _controller = manager.ensure_controller(target.clone()).await;
        let snapshot = manager.get_snapshot(&target).await;
        assert!(
            snapshot.as_ref().is_some_and(|s| !s.sendable),
            "controller snapshot must be non-sendable in this fixture: {snapshot:?}"
        );

        // Seed the destination transport so the ready WebSocket wire is
        // materialized for the dest before the reliable send is issued.
        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("seed send materializes the WebSocket destination");
        let dest = Dest::peer(target.clone());
        assert!(transport.has_outbound_materialization(&dest).await);

        gate.send_message_with_type(&target, PayloadType::RpcReliable, RpcEnvelope::default())
            .await
            .expect("reliable send must be admitted over the ready WebSocket fallback");

        assert_eq!(
            ws_sends.load(Ordering::SeqCst),
            2,
            "both sends must ride the ready WebSocket lane despite the non-sendable controller"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transports_revision_wakes_on_every_materialization_transition() {
        use crate::transport::ConnType;

        // Wake source for readiness waiters that found no destination
        // ready-set (`wait_until_route_ready` parks only when the RTC
        // preflight blocks AND no fallback exists): every transports-map
        // transition — Connecting flight insert, Connected commit, removal —
        // must bump the revision while the map lock is held, so a waiter
        // parked before the transition re-runs its lookup afterwards instead
        // of expiring at the outer deadline. (Driving the full park-then-
        // materialize interleave end to end requires a live RTC session; the
        // revision contract is pinned here and consumed by the select arm in
        // wait_until_route_ready.)
        #[derive(Debug)]
        struct RevWsLane;

        #[derive(Debug)]
        struct RevWsWire;

        #[derive(Debug)]
        struct RevWsWireBuilder;

        #[async_trait]
        impl DataLane for RevWsLane {
            async fn send(&self, _data: bytes::Bytes) -> NetworkResult<()> {
                Ok(())
            }
            fn lane_type(&self) -> &'static str {
                "rev-ws-test"
            }
        }

        #[async_trait]
        impl WireHandle for RevWsWire {
            fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
                crate::transport::SecureChannelState::Verified
            }
            fn verified_peer_context(
                &self,
            ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
                Some(std::sync::Arc::new(
                    crate::transport::secure_channel::test_context(1),
                ))
            }
            fn connection_type(&self) -> ConnType {
                ConnType::WebSocket
            }
            fn priority(&self) -> u8 {
                1
            }
            async fn connect(&self) -> NetworkResult<()> {
                Ok(())
            }
            fn is_connected(&self) -> bool {
                true
            }
            async fn close(&self) -> NetworkResult<()> {
                Ok(())
            }
            async fn get_lane(&self, _t: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
                Ok(Arc::new(RevWsLane))
            }
        }

        #[async_trait]
        impl WireBuilder for RevWsWireBuilder {
            async fn create_connections(
                &self,
                _d: &Dest,
            ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
                Ok(vec![Arc::new(RevWsWire)])
            }
        }

        let transport = Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(RevWsWireBuilder),
        ));
        let mut revision = transport.watch_transports_revision();
        assert_eq!(*revision.borrow_and_update(), 0);

        // Materialize: inserting the Connecting flight and committing the
        // Connected DestTransport each bump the revision.
        let dest = Dest::peer(test_actr_id(2));
        let committed = transport
            .get_or_create_transport(&dest)
            .await
            .expect("destination must materialize");
        assert!(Arc::ptr_eq(&committed, &committed)); // keep the transport alive
        let after_commit = *revision.borrow_and_update();
        assert!(
            after_commit >= 2,
            "flight insert + Connected commit must each bump the revision: {after_commit}"
        );

        // Closing removes the destination and bumps again, so waiters also
        // re-run after a route disappears.
        transport
            .close_transport(&dest)
            .await
            .expect("close must succeed");
        assert!(
            *revision.borrow_and_update() > after_commit,
            "removal must bump the revision"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn at_most_once_survives_an_unsafe_reattempt_after_unknown() {
        // Adversarial pin for the safe-reattempt boundary: a lane may report
        // an honest `NotAttempted` failure (which earns the single bounded
        // reattempt), but the moment an attempt classifies as `Unknown` no
        // further wire write may happen — the third scripted outcome (`Ok`)
        // would be reached and delivered if the boundary regressed into an
        // unsafe replay.
        use crate::transport::SendAttemptResult;
        use std::collections::VecDeque;

        #[derive(Debug)]
        struct AdversarialLane {
            writes: Arc<AtomicUsize>,
            outcomes: tokio::sync::Mutex<VecDeque<SendAttemptResult>>,
        }

        #[async_trait]
        impl DataLane for AdversarialLane {
            async fn send_with_progress(&self, _data: bytes::Bytes) -> SendAttemptResult {
                self.writes.fetch_add(1, Ordering::SeqCst);
                self.outcomes
                    .lock()
                    .await
                    .pop_front()
                    .expect("script must cover every attempted write")
            }

            fn lane_type(&self) -> &'static str {
                "adversarial-at-most-once"
            }
        }

        #[derive(Debug)]
        struct AdversarialWire {
            lane: Arc<AdversarialLane>,
        }

        #[async_trait]
        impl WireHandle for AdversarialWire {
            fn secure_channel_state(&self) -> crate::transport::SecureChannelState {
                crate::transport::SecureChannelState::Verified
            }
            fn verified_peer_context(
                &self,
            ) -> Option<std::sync::Arc<crate::transport::VerifiedPeerContext>> {
                Some(std::sync::Arc::new(
                    crate::transport::secure_channel::test_context(1),
                ))
            }
            fn connection_type(&self) -> crate::transport::ConnType {
                crate::transport::ConnType::WebSocket
            }
            fn priority(&self) -> u8 {
                1
            }
            async fn connect(&self) -> NetworkResult<()> {
                Ok(())
            }
            fn is_connected(&self) -> bool {
                true
            }
            async fn close(&self) -> NetworkResult<()> {
                Ok(())
            }
            async fn get_lane(&self, _t: PayloadType) -> NetworkResult<Arc<dyn DataLane>> {
                Ok(self.lane.clone())
            }
        }

        #[derive(Debug)]
        struct AdversarialWireBuilder {
            wire: Arc<AdversarialWire>,
        }

        #[async_trait]
        impl WireBuilder for AdversarialWireBuilder {
            async fn create_connections(
                &self,
                _d: &Dest,
            ) -> NetworkResult<Vec<Arc<dyn WireHandle>>> {
                Ok(vec![self.wire.clone()])
            }
        }

        let writes = Arc::new(AtomicUsize::new(0));
        let outcomes = VecDeque::from(vec![
            // First write: proven pre-send closure — eligible for the single
            // bounded reattempt.
            SendAttemptResult::failed_pre_send(NetworkError::DataChannelClosed(
                "closed before write".into(),
            )),
            // Second write: an ambiguous failure. Any further write here
            // would be an unsafe replay.
            SendAttemptResult::failed(
                NetworkError::SendError("ambiguous partial write".into()),
                DeliveryProgress::Unknown,
            ),
            // Third outcome: only reached if the boundary regresses.
            SendAttemptResult::submitted(),
        ]);

        let gate = PeerGate::for_test(Arc::new(PeerTransport::new(
            test_actr_id(1),
            Arc::new(AdversarialWireBuilder {
                wire: Arc::new(AdversarialWire {
                    lane: Arc::new(AdversarialLane {
                        writes: writes.clone(),
                        outcomes: tokio::sync::Mutex::new(outcomes),
                    }),
                }),
            }),
        )));

        let err = gate
            .send_tell_with_type_until(
                &test_actr_id(2),
                PayloadType::RpcReliable,
                RpcEnvelope {
                    request_id: "at-most-once-tell".to_string(),
                    ..RpcEnvelope::default()
                },
                RpcDeadline::from_duration(Duration::from_secs(1)),
            )
            .await
            .expect_err("the ambiguous attempt must surface");

        assert!(
            matches!(
                &err,
                ActrError::DeliveryUncertain { operation_id, cause }
                    if operation_id == "at-most-once-tell"
                        && cause.contains("ambiguous partial write")
            ),
            "got {err:?}"
        );
        assert!(!err.is_retryable());
        assert_eq!(
            writes.load(Ordering::SeqCst),
            2,
            "exactly two wire writes: initial + one safe reattempt; the Unknown attempt must never be replayed"
        );
    }
}

#[cfg(test)]
#[path = "peer_gate_websocket_tests.rs"]
mod websocket_tests;
