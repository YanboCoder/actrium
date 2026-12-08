//! Controller task tests: prove the reducer/effect/mailbox wiring under real
//! async timing, using a fake `SessionFactory` + fake `SessionOps` (no network,
//! deterministic). These cover T1 race scenarios end-to-end through the
//! event loop — close-during-build (late success/failure), the full
//! offerer/answerer flows to `Sendable`, and multi-controller isolation.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use actr_protocol::ActrId;
use async_trait::async_trait;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};

use webrtc::error::Error as RtcError;
use webrtc::peer_connection::{
    RTCConfiguration, RTCIceCandidateInit, RTCPeerConnectionState, RTCSdpType,
    RTCSessionDescription,
};

use crate::wire::webrtc::rtc::event_handler::WebRtcEventHandler;
use crate::wire::webrtc::rtc::events::PeerDriverEvent;
use crate::wire::webrtc::rtc::signaling::SignalingDispatch;
use crate::wire::webrtc::rtc::status::RtcPeerSnapshot;

use super::adapter::ActrRtpSender;
use super::controller::{RtcPeerController, SignalingDispatchOutcome};
use super::effects::{SessionFactory, SessionOps};
use super::handle::RtcPeerControllerHandle;
use super::reducer::{LaneEvent, SignalingMessage};
use crate::wire::webrtc::rtc::status::LaneKind;

const WAIT: Duration = Duration::from_secs(5);

/// Bound for a retained-critical-signaling release. The gate-opening watch
/// edge wakes the controller directly and the next event-loop turn flushes the
/// retained slot, so a delivery that needs anything close to `WAIT` is not the
/// prompt release this regression is about.
const RETENTION_RELEASE_WAIT: Duration = Duration::from_secs(1);

/// Bound for confirming that a controller turn did *not* replay a consumed
/// retained slot. An event-loop turn runs `flush_retry_signaling` before it
/// selects on any input, so a wrongful second delivery is due immediately; this
/// only has to outlast the wake-up, not any production timer.
const NO_REPLAY_WAIT: Duration = Duration::from_millis(500);

fn test_actr_id(serial_number: u64) -> ActrId {
    ActrId {
        realm: "test@example.com".to_string(),
        serial_number,
    }
}

fn desc(sdp_type: RTCSdpType) -> RTCSessionDescription {
    let mut d = RTCSessionDescription::default();
    d.sdp_type = sdp_type;
    d.sdp = format!("fake-{sdp_type:?}");
    d
}

// ── fake session ops / factory ──────────────────────────────────────────────

/// A `SessionOps` whose methods succeed with canned descriptions.
struct FakeSessionOps;

#[async_trait]
impl SessionOps for FakeSessionOps {
    async fn create_offer(&self) -> Result<RTCSessionDescription, RtcError> {
        Ok(desc(RTCSdpType::Offer))
    }
    async fn create_answer(&self) -> Result<RTCSessionDescription, RtcError> {
        Ok(desc(RTCSdpType::Answer))
    }
    async fn set_local_description(&self, _d: RTCSessionDescription) -> Result<(), RtcError> {
        Ok(())
    }
    async fn set_remote_description(&self, _d: RTCSessionDescription) -> Result<(), RtcError> {
        Ok(())
    }
    async fn add_ice_candidate(&self, _c: RTCIceCandidateInit) -> Result<(), RtcError> {
        Ok(())
    }
    async fn restart_ice(&self) -> Result<(), RtcError> {
        Ok(())
    }
    async fn set_configuration(&self, _config: RTCConfiguration) -> Result<(), RtcError> {
        Ok(())
    }
    async fn create_data_channel(
        &self,
        label: &str,
        _init: webrtc::data_channel::RTCDataChannelInit,
    ) -> Result<Arc<dyn super::adapter::LaneDataChannel>, RtcError> {
        // Reports OnOpen via the fake so the offerer's readiness anchor reaches
        // Sendable through the real pump path.
        Ok(super::effects::test_support::fake_data_channel(label))
    }
    async fn add_track(
        &self,
        _track: Arc<dyn webrtc::media_stream::track_local::TrackLocal>,
    ) -> Result<Arc<dyn ActrRtpSender>, RtcError> {
        Ok(Arc::new(
            crate::wire::webrtc::rtc::media::test_support::FakeRtpSender::new(1),
        ))
    }
    async fn remove_track(&self, _sender: &Arc<dyn ActrRtpSender>) -> Result<(), RtcError> {
        Ok(())
    }
    async fn get_senders(&self) -> Vec<Arc<dyn ActrRtpSender>> {
        Vec::new()
    }
    async fn get_stats(&self) -> webrtc::peer_connection::RTCStatsReport {
        Default::default()
    }
    async fn close(&self) -> Result<(), RtcError> {
        Ok(())
    }
}

/// A pending `build()` the test completes manually (controls build timing).
struct BuildRequest {
    handler: Arc<WebRtcEventHandler>,
    respond: oneshot::Sender<Result<Arc<dyn SessionOps>, RtcError>>,
}

/// A factory that defers each `build()` to the test via a channel, so tests
/// decide exactly when (and whether) a build completes.
struct FakeSessionFactory {
    builds: mpsc::Sender<BuildRequest>,
}

#[async_trait]
impl SessionFactory for FakeSessionFactory {
    async fn build(
        &self,
        handler: Arc<WebRtcEventHandler>,
    ) -> Result<Arc<dyn SessionOps>, RtcError> {
        let (tx, rx) = oneshot::channel();
        // If the test is gone, fail the build rather than hang.
        self.builds
            .send(BuildRequest {
                handler,
                respond: tx,
            })
            .await
            .map_err(|_| RtcError::Other("fake factory closed".into()))?;
        rx.await
            .map_err(|_| RtcError::Other("build dropped".into()))?
    }
}

/// Harness: a controller under test plus the knobs to drive it.
struct Harness {
    handle: RtcPeerControllerHandle,
    lane_tx: mpsc::Sender<LaneEvent>,
    signaling_rx: mpsc::Receiver<SignalingDispatch>,
    builds: mpsc::Receiver<BuildRequest>,
    /// Every critical-signaling gate decision the controller made, in order.
    /// This is the only way a test can tell a dispatch that met a closed gate
    /// from one that met an open gate: both leave the snapshot and the
    /// signaling queue identical until some later turn.
    dispatch_outcomes: mpsc::UnboundedReceiver<(SignalingDispatchOutcome, u64)>,
    /// Kept alive so the broadcast sender is not dropped (which would close
    /// the controller's network event receiver and exit its event loop).
    _supervisor: crate::wire::webrtc::rtc::recovery::RtcRecoverySupervisor,
    _task: tokio::task::JoinHandle<()>,
}

fn spawn_harness(serial: u64) -> Harness {
    spawn_harness_with_signaling_capacity(serial, 16)
}

/// A harness whose shared signaling queue has an explicit (small) capacity, to
/// exercise N2 full-queue backpressure deterministically.
fn spawn_harness_with_signaling_capacity(serial: u64, capacity: usize) -> Harness {
    let (signaling_tx, signaling_rx) = mpsc::channel(capacity);
    let (builds_tx, builds_rx) = mpsc::channel(16);
    let factory = Arc::new(FakeSessionFactory { builds: builds_tx });
    let inbound = std::sync::Arc::new(crate::wire::webrtc::rtc::inbound::InboundRouter::discard());
    let supervisor = crate::wire::webrtc::rtc::recovery::RtcRecoverySupervisor::new();
    supervisor.set_signaling_generation(Some(0));
    let (outcome_tx, dispatch_outcomes) = mpsc::unbounded_channel();
    let dispatch_observer: super::controller::SignalingDispatchObserver =
        Arc::new(move |outcome, generation| {
            let _ = outcome_tx.send((outcome, generation));
        });
    let (handle, lane_tx, task) = RtcPeerController::spawn(
        test_actr_id(serial),
        factory,
        signaling_tx,
        supervisor.subscribe(),
        supervisor.subscribe_signaling_generation(),
        crate::wire::webrtc::rtc::peer::controller::SharedNodeDeps {
            inbound,
            media_registry: None,
            actr_channel_identity: None,
            buffer_config: crate::wire::webrtc::rtc::config::RtcBufferConfig::default(),
            #[cfg(feature = "test-utils")]
            driver_event_observer: None,
            #[cfg(feature = "test-utils")]
            signaling_dispatch_observer: Some(dispatch_observer),
            controller_lifecycle_id: 1,
            peer_generation_invalidated: None,
            peer_sendability_changed: None,
            peer_transport_retired: None,
            peer_snapshot_events: None,
            recovery_obligations: None,
        },
    );
    Harness {
        handle,
        lane_tx,
        signaling_rx,
        builds: builds_rx,
        dispatch_outcomes,
        _supervisor: supervisor,
        _task: task,
    }
}

/// Wait for the next build request and return it.
async fn next_build(h: &mut Harness) -> BuildRequest {
    timeout(WAIT, h.builds.recv())
        .await
        .expect("timed out waiting for a build request")
        .expect("build channel closed")
}

/// Complete a pending build with a session (or an error). Uses `is_ok` so the
/// test does not require the session payload to be `Debug`.
fn complete_build(build: BuildRequest, result: Result<Arc<dyn SessionOps>, RtcError>) {
    assert!(
        build.respond.send(result).is_ok(),
        "build response should be delivered to the awaiting factory"
    );
}

/// A successful build with the canned fake session.
fn succeed_build(build: BuildRequest) {
    complete_build(build, Ok(Arc::new(FakeSessionOps)));
}

/// A fake session whose `set_local_description` the test can hold open.
///
/// A blocked `set_local_description` is the last point before the controller
/// reduces the completion and hands the local description to the signaling
/// router, so holding it open pins the controller exactly one step short of
/// `SendSignaling`. Releasing it then lets the test prove which synchronous
/// gate decision that dispatch met, instead of racing an unsynchronized
/// pipeline against a generation commit.
struct GatedSessionOps {
    /// Set while a `set_local_description` is parked and has not been released.
    /// `released` is the signal that lets a parked call return. The test can
    /// only reach [`Self::release_one`] after the controller has arrived here,
    /// so releasing the call — and therefore letting the controller reach
    /// `SendSignaling` — always happens after the test saw it parked.
    parked: AtomicBool,
    released: Notify,
    armed: AtomicBool,
}

impl GatedSessionOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            parked: AtomicBool::new(false),
            released: Notify::new(),
            armed: AtomicBool::new(false),
        })
    }

    /// Hold the next `set_local_description` until [`Self::release_one`].
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Whether a `set_local_description` is currently parked.
    fn is_parked(&self) -> bool {
        self.parked.load(Ordering::SeqCst)
    }

    /// Release the parked `set_local_description`. Returns whether one was
    /// actually parked: `false` means the controller had already got past it,
    /// so the caller's gate-closed and gate-open assertions are not testing the
    /// order they claim to.
    fn release_one(&self) -> bool {
        if !self.parked.swap(false, Ordering::SeqCst) {
            return false;
        }
        self.released.notify_one();
        true
    }
}

/// Park a held `set_local_description` until the test releases it. Callers only
/// arm the gate for a session whose `set_local_description` they expect to
/// reach, so an unarmed call completes immediately.
async fn park_if_armed(ops: &GatedSessionOps) {
    if !ops.armed.swap(false, Ordering::SeqCst) {
        return;
    }
    let released = ops.released.notified();
    ops.parked.store(true, Ordering::SeqCst);
    released.await;
}

#[async_trait]
impl SessionOps for GatedSessionOps {
    async fn create_offer(&self) -> Result<RTCSessionDescription, RtcError> {
        Ok(desc(RTCSdpType::Offer))
    }
    async fn create_answer(&self) -> Result<RTCSessionDescription, RtcError> {
        Ok(desc(RTCSdpType::Answer))
    }
    async fn set_local_description(&self, _d: RTCSessionDescription) -> Result<(), RtcError> {
        park_if_armed(self).await;
        Ok(())
    }
    async fn set_remote_description(&self, _d: RTCSessionDescription) -> Result<(), RtcError> {
        Ok(())
    }
    async fn add_ice_candidate(&self, _candidate: RTCIceCandidateInit) -> Result<(), RtcError> {
        Ok(())
    }
    async fn restart_ice(&self) -> Result<(), RtcError> {
        Ok(())
    }
    async fn set_configuration(&self, _config: RTCConfiguration) -> Result<(), RtcError> {
        Ok(())
    }
    async fn create_data_channel(
        &self,
        label: &str,
        _init: webrtc::data_channel::RTCDataChannelInit,
    ) -> Result<Arc<dyn super::adapter::LaneDataChannel>, RtcError> {
        Ok(super::effects::test_support::fake_data_channel(label))
    }
    async fn add_track(
        &self,
        _track: Arc<dyn webrtc::media_stream::track_local::TrackLocal>,
    ) -> Result<Arc<dyn ActrRtpSender>, RtcError> {
        Ok(Arc::new(
            crate::wire::webrtc::rtc::media::test_support::FakeRtpSender::new(1),
        ))
    }
    async fn remove_track(&self, _sender: &Arc<dyn ActrRtpSender>) -> Result<(), RtcError> {
        Ok(())
    }
    async fn get_senders(&self) -> Vec<Arc<dyn ActrRtpSender>> {
        Vec::new()
    }
    async fn get_stats(&self) -> webrtc::peer_connection::RTCStatsReport {
        Default::default()
    }
    async fn close(&self) -> Result<(), RtcError> {
        Ok(())
    }
}

/// Wait until the snapshot satisfies `pred`, returning it.
async fn await_snapshot(
    h: &Harness,
    what: &str,
    pred: impl Fn(&RtcPeerSnapshot) -> bool,
) -> RtcPeerSnapshot {
    let mut rx = h.handle.subscribe();
    timeout(WAIT, async move {
        loop {
            let snap = rx.borrow().clone();
            if pred(&snap) {
                return snap;
            }
            rx.changed().await.expect("snapshot channel closed");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for snapshot: {what}"))
}

/// Act as the signaling server: read the controller's `RoleNegotiation` and
/// answer with a `RoleAssignment`. The connect flow is role-negotiated, so a
/// build only starts after this.
async fn assign_role(h: &mut Harness, is_offerer: bool) {
    let dispatch = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("timed out waiting for role negotiation")
        .expect("signaling closed");
    assert!(
        matches!(&dispatch.message, SignalingMessage::RoleNegotiation),
        "expected RoleNegotiation, got {:?}",
        dispatch.message
    );
    h.handle
        .apply_role_assignment(is_offerer)
        .await
        .expect("send role assignment");
}

// ── full-flow tests ─────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_offerer_flow_reaches_sendable() {
    let mut h = spawn_harness(1);
    h.handle.connect().await.expect("send connect");

    // Server assigns the offerer role → the build starts.
    assign_role(&mut h, true).await;
    let build = next_build(&mut h).await;
    let handler = build.handler.clone();
    succeed_build(build);

    // The controller sends the local offer to the signaling router.
    let dispatch = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("timed out waiting for offer")
        .expect("signaling closed");
    assert_eq!(dispatch.peer, test_actr_id(1));
    assert!(matches!(&dispatch.message, SignalingMessage::Offer { .. }));

    // Remote answers; controller applies it.
    h.handle
        .apply_remote_description(desc(RTCSdpType::Answer))
        .await
        .expect("send answer");

    // Transport connects, then the RpcReliable anchor opens → Sendable.
    handler
        .mailbox()
        .try_publish(PeerDriverEvent::PeerConnectionStateChanged {
            generation: 1,
            state: RTCPeerConnectionState::Connected,
        });
    h.lane_tx
        .send(LaneEvent::Opened {
            generation: 1,
            lane: LaneKind::RpcReliable,
        })
        .await
        .expect("send lane open");

    let snapshot = await_snapshot(&h, "sendable", |s| s.sendable).await;
    assert!(snapshot.sendable);
    assert_eq!(snapshot.status, actr_framework::WebRtcPeerStatus::Connected);
    assert_eq!(snapshot.pc_generation, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_answerer_flow_reaches_sendable() {
    let mut h = spawn_harness(2);
    // Incoming offer → controller builds and answers.
    h.handle
        .apply_remote_description(desc(RTCSdpType::Offer))
        .await
        .expect("send offer");

    let build = next_build(&mut h).await;
    let handler = build.handler.clone();
    succeed_build(build);

    // The answerer sends its answer to the router.
    let dispatch = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("timed out waiting for answer")
        .expect("signaling closed");
    assert!(matches!(&dispatch.message, SignalingMessage::Answer { .. }));

    handler
        .mailbox()
        .try_publish(PeerDriverEvent::PeerConnectionStateChanged {
            generation: 1,
            state: RTCPeerConnectionState::Connected,
        });
    h.lane_tx
        .send(LaneEvent::Opened {
            generation: 1,
            lane: LaneKind::RpcReliable,
        })
        .await
        .expect("send lane open");

    let snapshot = await_snapshot(&h, "sendable", |s| s.sendable).await;
    assert!(snapshot.sendable);
}

// ── close-during-build ──────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_close_during_build_late_success() {
    let mut h = spawn_harness(1);
    h.handle.connect().await.expect("send connect");
    assign_role(&mut h, true).await;

    // Build is now in flight (blocked awaiting the test's response).
    let build = next_build(&mut h).await;

    // Close while the build is in flight.
    h.handle.close().await.expect("send close");

    // The build completes *late*, successfully. The orphan must be closed.
    succeed_build(build);

    // The controller must converge to Idle and never become sendable.
    let snapshot = await_snapshot(&h, "idle after close", |s| {
        s.status == actr_framework::WebRtcPeerStatus::Idle && !s.sendable && s.pc_generation == 0
    })
    .await;
    assert!(!snapshot.sendable);
    assert_eq!(snapshot.pc_generation, 0, "no active session remains");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_close_during_build_late_failure() {
    let mut h = spawn_harness(1);
    h.handle.connect().await.expect("send connect");
    assign_role(&mut h, true).await;
    let build = next_build(&mut h).await;

    h.handle.close().await.expect("send close");

    // The build fails late; nothing to close, barrier releases to Idle.
    complete_build(build, Err(RtcError::Other("build failed".into())));

    let snapshot = await_snapshot(&h, "idle after close", |s| {
        s.status == actr_framework::WebRtcPeerStatus::Idle && !s.sendable
    })
    .await;
    assert!(!snapshot.sendable);
}

/// RFC task-convergence contract: an abnormal Controller exit (all command
/// handles dropped) must cancel and join an in-flight build. The build may not
/// remain detached and later install a Session after the Controller is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_exit_cancels_and_joins_inflight_build() {
    let mut h = spawn_harness(2);
    h.handle.connect().await.expect("send connect");
    assign_role(&mut h, true).await;
    let build = next_build(&mut h).await;

    let Harness {
        handle,
        lane_tx: _lane_tx,
        signaling_rx: _signaling_rx,
        builds: _builds,
        dispatch_outcomes: _dispatch_outcomes,
        _supervisor,
        _task,
    } = h;
    drop(handle);

    timeout(WAIT, _task)
        .await
        .expect("controller exit did not converge with an in-flight build")
        .expect("controller task panicked");
    assert!(
        build.respond.send(Ok(Arc::new(FakeSessionOps))).is_err(),
        "runner teardown must abort and join the build receiver"
    );
}

/// T2 resource-boundary contract: a remote DataChannel callback may fire
/// before `build()` returns. The raw channel remains in the generation-owned
/// registry, the Controller retains only its token, and acceptance is retried
/// after the Session is installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_channel_discovered_during_build_is_accepted_once_session_exists() {
    let mut h = spawn_harness(21);
    h.handle
        .apply_remote_description(desc(RTCSdpType::Offer))
        .await
        .expect("send incoming offer");
    let build = next_build(&mut h).await;
    let handler = build.handler.clone();
    let resources = handler.resources();

    handler
        .on_test_data_channel(super::effects::test_support::fake_data_channel(
            "RPC_RELIABLE",
        ))
        .await;
    tokio::task::yield_now().await;
    assert!(
        h.handle.lane_handle(1, LaneKind::RpcReliable).is_none(),
        "token cannot be accepted before the physical Session is installed"
    );

    succeed_build(build);
    timeout(WAIT, async {
        loop {
            if h.handle.lane_handle(1, LaneKind::RpcReliable).is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deferred DataChannel token was not accepted after build");
    assert_eq!(
        resources.len(),
        0,
        "accepted token consumes the raw resource"
    );

    h.handle.close().await.expect("close controller");
    timeout(WAIT, h._task)
        .await
        .expect("controller teardown timed out")
        .expect("controller task panicked");
}

/// Invalid metadata cannot leave an unowned raw resource behind. Rejection
/// explicitly closes and removes the channel even while the Session is still
/// building.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_remote_channel_token_is_closed_and_removed_during_build() {
    use std::sync::atomic::Ordering;
    let mut h = spawn_harness(22);
    h.handle
        .apply_remote_description(desc(RTCSdpType::Offer))
        .await
        .expect("send incoming offer");
    let build = next_build(&mut h).await;
    let handler = build.handler.clone();
    let resources = handler.resources();
    let channel = super::effects::test_support::recording_data_channel("UNKNOWN_LANE");

    handler.on_test_data_channel(channel.clone()).await;
    timeout(WAIT, async {
        loop {
            if channel.close_calls.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("rejected DataChannel was not closed");
    assert_eq!(
        resources.len(),
        0,
        "rejected token is removed from registry"
    );
    assert!(h.handle.lane_handle(1, LaneKind::RpcReliable).is_none());

    succeed_build(build);
    h.handle.close().await.expect("close controller");
    timeout(WAIT, h._task)
        .await
        .expect("controller teardown timed out")
        .expect("controller task panicked");
}

// ── multi-controller isolation ──────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiple_controllers_run_in_parallel_isolated() {
    let mut a = spawn_harness(10);
    let mut b = spawn_harness(11);

    a.handle.connect().await.expect("connect a");
    b.handle.connect().await.expect("connect b");
    assign_role(&mut a, true).await;
    assign_role(&mut b, true).await;

    // Both build concurrently; each controller is independent.
    let build_a = next_build(&mut a).await;
    let build_b = next_build(&mut b).await;
    let handler_a = build_a.handler.clone();
    succeed_build(build_a);
    succeed_build(build_b);

    // Drive only A to sendable; B stays connecting.
    let _dispatch = timeout(WAIT, a.signaling_rx.recv()).await.unwrap().unwrap();
    a.handle
        .apply_remote_description(desc(RTCSdpType::Answer))
        .await
        .unwrap();
    handler_a
        .mailbox()
        .try_publish(PeerDriverEvent::PeerConnectionStateChanged {
            generation: 1,
            state: RTCPeerConnectionState::Connected,
        });
    a.lane_tx
        .send(LaneEvent::Opened {
            generation: 1,
            lane: LaneKind::RpcReliable,
        })
        .await
        .unwrap();

    let snap_a = await_snapshot(&a, "a sendable", |s| s.sendable).await;
    assert!(snap_a.sendable);

    // B is unaffected by A's progress.
    let snap_b = b.handle.snapshot();
    assert!(!snap_b.sendable, "controller B must be isolated from A");
    assert_eq!(snap_b.peer, test_actr_id(11));

    // Explicitly close A; B remains independently controlled.
    a.handle.close().await.unwrap();
    let _ = await_snapshot(&a, "a idle", |s| {
        s.status == actr_framework::WebRtcPeerStatus::Idle
    })
    .await;
    assert!(!b.handle.snapshot().sendable);
    assert_eq!(b.handle.snapshot().peer, test_actr_id(11));
}

/// N1 regression: the controller task must converge on a *terminal* Close even
/// when a stale handle clone still holds the command channel open. Before the
/// fix, the run loop only exited on command-channel closure (every handle
/// dropped), so a leaked clone hung `close_peer`'s join.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_exits_on_terminal_close_despite_leaked_handle() {
    let mut h = spawn_harness(1);
    h.handle.connect().await.expect("send connect");
    assign_role(&mut h, true).await;
    let build = next_build(&mut h).await;
    succeed_build(build);

    // Leak a handle clone that is never dropped: it keeps the command channel
    // open even after the original handle is closed.
    let leaked = h.handle.clone();

    h.handle.close().await.expect("send close");

    // The controller must exit on the terminal close barrier, not wait for the
    // (still-open) command channel to close.
    timeout(WAIT, h._task)
        .await
        .expect("controller did not exit on terminal close (leaked handle)")
        .expect("controller task panicked");

    drop(leaked);
}

/// N2 backpressure: a full shared signaling queue must not stall the controller
/// (one peer's storm never blocks another), and drops are counted in the
/// `signaling_dropped` metric rather than silently lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_signaling_queue_drops_and_counts_without_stalling() {
    // A capacity-1 signaling queue that is never drained, so it fills after the
    // first signaling message.
    let mut h = spawn_harness_with_signaling_capacity(1, 1);

    // Connect sends RoleNegotiation, filling the queue.
    h.handle.connect().await.expect("send connect");

    // Drive the offerer to send an offer (and beyond) on the full queue. These
    // sends must drop (counted) rather than block the event loop.
    h.handle
        .apply_role_assignment(true)
        .await
        .expect("assign offerer");
    let build = next_build(&mut h).await;
    succeed_build(build);

    // The controller must stay responsive on the full queue: it keeps producing
    // snapshots and the drop metric climbs past zero. A stalling controller
    // (blocking `.send().await`) would never get here.
    let snap = timeout(WAIT, async {
        loop {
            let snap = h.handle.snapshot();
            if snap.signaling_dropped >= 1 {
                return snap;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("signaling_dropped metric did not increment on a full queue");

    assert!(
        snap.signaling_dropped >= 1,
        "expected dropped signaling to be counted, got {}",
        snap.signaling_dropped
    );

    // The controller is still alive and obeys a terminal close (no stall).
    h.handle.close().await.expect("send close");
    timeout(WAIT, h._task)
        .await
        .expect("controller stalled on the full signaling queue")
        .expect("controller task panicked");
}

/// N2 follow-up: critical SDP retained on a full queue must be retried once
/// the queue drains — the reducer already marked the attempt announced, so a
/// plain drop would strand negotiation (no attempt reset, `Connect` ignored
/// outside `Idle`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_queue_retains_critical_sdp_and_retries_once_drained() {
    // Capacity-1 queue; the initial RoleNegotiation fills it.
    let mut h = spawn_harness_with_signaling_capacity(1, 1);
    h.handle.connect().await.expect("send connect");
    h.handle
        .apply_role_assignment(true)
        .await
        .expect("assign offerer");
    let build = next_build(&mut h).await;
    succeed_build(build);

    // The offer hits the full queue: counted as dropped-observable, but now
    // retained instead of lost.
    timeout(WAIT, async {
        loop {
            if h.handle.snapshot().signaling_dropped >= 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("full queue did not increment signaling_dropped");

    // Drain the queued RoleNegotiation to make capacity.
    let Ok(Some(first)) = timeout(WAIT, h.signaling_rx.recv()).await else {
        panic!("expected the queued RoleNegotiation");
    };
    assert!(matches!(&first.message, SignalingMessage::RoleNegotiation));

    // Releasing queue capacity itself arms the retry wake; no unrelated
    // command or recovery event is required to re-deliver the retained SDP.
    // (This must fail if `arm_signaling_retry_wake`, the wake select arm, or
    // the armed-flag reset regresses.)
    let Ok(Some(retried)) = timeout(WAIT, h.signaling_rx.recv()).await else {
        panic!("retained SDP was not retried after the queue drained");
    };
    assert!(
        matches!(&retried.message, SignalingMessage::Offer { .. }),
        "expected the retained offer, got {:?}",
        retried.message
    );

    h.handle.close().await.expect("send close");
}

/// Drive the Answerer through its initial connection to `Sendable`, then
/// withdraw the signaling generation and drive the accepted loss edge that
/// starts recovery. This leaves the controller `Recovering` with the signaling
/// gate closed: the precondition both gated-critical-signaling regressions
/// share before they inject the fact whose response must be retained.
async fn drive_gated_answerer_into_recovery(
    h: &mut Harness,
    session: Arc<dyn SessionOps>,
    what: &str,
) -> (Arc<WebRtcEventHandler>, RtcPeerSnapshot) {
    h.handle
        .apply_remote_description(desc(RTCSdpType::Offer))
        .await
        .expect("send initial offer");
    let build = next_build(h).await;
    let handler = build.handler.clone();
    complete_build(build, Ok(session));

    let initial_answer = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("timed out waiting for initial answer")
        .expect("signaling closed");
    assert!(matches!(
        initial_answer.message,
        SignalingMessage::Answer { .. }
    ));
    handler
        .mailbox()
        .try_publish(PeerDriverEvent::PeerConnectionStateChanged {
            generation: 1,
            state: RTCPeerConnectionState::Connected,
        });
    h.lane_tx
        .send(LaneEvent::Opened {
            generation: 1,
            lane: LaneKind::RpcReliable,
        })
        .await
        .expect("send lane open");
    await_snapshot(h, what, |snapshot| snapshot.sendable).await;

    h._supervisor.set_signaling_generation(None);
    // Network event handling reconciles the signaling watch before reducing
    // the event itself, so this accepted loss edge proves the controller has
    // observed the closed gate without exposing internal gate state in the
    // public snapshot.
    h._supervisor
        .publish(crate::wire::webrtc::rtc::recovery::RtcNetworkEvent::NetworkUnavailable);
    let recovering = await_snapshot(h, "signaling-gated recovery", |snapshot| {
        snapshot.status == actr_framework::WebRtcPeerStatus::Recovering && !snapshot.sendable
    })
    .await;
    (handler, recovering)
}

/// Wait for the recovery Answer to reach the held `set_local_description`,
/// while the signaling gate stays closed. Releasing a call the controller has
/// not reached yet would let `release_one` race the pipeline it is meant to
/// pin, so the caller must observe the park first. Also asserts nothing escaped
/// while the pipeline ran to the call.
async fn await_parked_local_description(h: &mut Harness, ops: &GatedSessionOps, what: &str) {
    let deadline = Instant::now() + WAIT;
    while !ops.is_parked() {
        assert!(
            h.signaling_rx.try_recv().is_err(),
            "signaling escaped a closed signaling gate: {what}"
        );
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the recovery Answer to reach set_local_description: {what}"
        );
        sleep(Duration::from_millis(1)).await;
    }
}

/// Wait for the controller to report one specific critical-signaling gate
/// decision, skipping the decisions that earlier phases already produced (the
/// initial negotiation's dispatches are all `Sent`). `gate_stays_closed`
/// keeps the queue-empty assertion active while awaiting the closed-gate
/// decision; after the gate reopens, a flush enqueues before reporting its
/// outcome, so that assertion would race the intended delivery.
///
/// The controller executes `SendSignaling` inline and the decision it makes is
/// otherwise invisible: a dispatch that a closed gate retained and one that an
/// open gate sent both leave the snapshot — and the signaling queue — identical
/// until some later turn. Waiting on a snapshot revision or a delivery timeout
/// therefore cannot prove which decision ran, and a regression that opens the
/// gate too early would still pass. Waiting on the reported decision can.
///
/// Fails on the first *other* closed-gate decision, which is never expected
/// here, and on any signaling escaping while the gate is closed. `within` is
/// the budget for the decision to be reported.
async fn await_dispatch_outcome(
    h: &mut Harness,
    wanted: SignalingDispatchOutcome,
    within: Duration,
    gate_stays_closed: bool,
    what: &str,
) -> u64 {
    let deadline = Instant::now() + within;
    loop {
        if gate_stays_closed {
            assert!(
                h.signaling_rx.try_recv().is_err(),
                "signaling escaped a closed signaling gate: {what}"
            );
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {wanted:?}: {what}"
        );
        match timeout(Duration::from_millis(1), h.dispatch_outcomes.recv()).await {
            Ok(Some((outcome, generation))) => {
                if outcome.is_gate_closed_resolution() && outcome != wanted {
                    panic!(
                        "unexpected closed-gate decision {outcome:?} while awaiting {wanted:?}: {what}"
                    );
                }
                if outcome == wanted {
                    return generation;
                }
            }
            Ok(None) => panic!("dispatch observer closed while awaiting {wanted:?}: {what}"),
            Err(_) => {}
        }
    }
}

/// A terminal Answerer failure must wake the Offerer even when the lifecycle
/// supervisor has temporarily withdrawn signaling. The request is critical
/// signaling and must remain queued until a committed generation is available.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_closed_retains_answerer_restart_request_until_signaling_returns() {
    let mut h = spawn_harness(711);
    let (handler, recovering) =
        drive_gated_answerer_into_recovery(&mut h, Arc::new(FakeSessionOps), "answerer sendable")
            .await;

    handler
        .mailbox()
        .try_publish(PeerDriverEvent::PeerConnectionStateChanged {
            generation: 1,
            state: RTCPeerConnectionState::Failed,
        });
    await_snapshot(&h, "failed answerer parked", |snapshot| {
        snapshot.revision > recovering.revision
            && snapshot.status == actr_framework::WebRtcPeerStatus::Recovering
            && !snapshot.sendable
    })
    .await;
    assert!(
        h.signaling_rx.try_recv().is_err(),
        "restart request must wait behind the closed signaling gate"
    );

    h._supervisor.set_signaling_generation(Some(1));
    let request = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("timed out waiting for retained restart request")
        .expect("signaling closed");
    assert!(matches!(
        &request.message,
        SignalingMessage::IceRestartRequest { attempt: 1, .. }
    ));
    h.handle.close().await.expect("close answerer controller");
}

/// Regression for issue #234: an Answerer may receive the Offer that repairs a
/// recovery attempt while the lifecycle supervisor has temporarily withdrawn
/// the signaling generation. The Answer is critical signaling and must remain
/// queued until the gate opens; losing it makes the Offerer wait for its next
/// six-second recovery-attempt deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_closed_retains_recovery_answer_until_signaling_returns() {
    let mut h = spawn_harness(712);
    let ops = GatedSessionOps::new();
    // The gate is armed for the recovery offer, so the initial connection —
    // which also runs `set_local_description` — completes ungated.
    let (_, _) =
        drive_gated_answerer_into_recovery(&mut h, ops.clone(), "initial answerer sendable").await;
    // Hold the session's next `set_local_description`. `drive_gated` already
    // withdrew the signaling generation and left it withdrawn, so everything
    // the recovery Answer does from here meets a closed gate.
    ops.arm();
    // This is the Offerer wake that was visible in the iOS log. It arrives
    // while the Answerer's signaling generation is still unavailable.
    h.handle
        .apply_signaling_message_with_span(
            SignalingMessage::IceRestartOffer {
                desc: Box::new(desc(RTCSdpType::Offer)),
                exchange_id: "issue-234-recovery-offer".to_string(),
            },
            tracing::Span::current(),
        )
        .await
        .expect("send recovery offer");

    // Release the held `set_local_description`, letting the controller reduce
    // the Answer and reach `SendSignaling`. The gate is still closed, so the
    // critical signaling has to be retained rather than dropped — and the
    // controller has to say so before the gate opens, or this proves nothing.
    await_parked_local_description(&mut h, &ops, "recovery Answer").await;
    assert!(
        ops.release_one(),
        "the recovery Answer must still be parked at set_local_description"
    );
    let answered_generation = await_dispatch_outcome(
        &mut h,
        SignalingDispatchOutcome::Retained,
        WAIT,
        true,
        "recovery Answer",
    )
    .await;
    assert!(
        h.signaling_rx.try_recv().is_err(),
        "recovery Answer must wait behind the closed signaling gate"
    );

    h._supervisor.set_signaling_generation(Some(2));
    let released = await_dispatch_outcome(
        &mut h,
        SignalingDispatchOutcome::RetainedFlushed,
        RETENTION_RELEASE_WAIT,
        false,
        "gate reopen",
    )
    .await;
    assert_eq!(
        released, answered_generation,
        "the retained Answer must be released under the generation it was answered for"
    );
    let retained_answer = h
        .signaling_rx
        .try_recv()
        .expect("the released Answer must still be on the signaling queue");
    match retained_answer.message {
        SignalingMessage::Answer { exchange_id, .. } => {
            assert_eq!(exchange_id.as_deref(), Some("issue-234-recovery-offer"));
        }
        other => panic!("expected retained recovery Answer, got {other:?}"),
    }

    // Give the controller another turn — an event-loop turn flushes the
    // retained slot before it selects on any input — and require that the
    // consumed slot was not replanted. Sampling the queue without a turn would
    // only show that nothing was *already* re-delivered.
    h._supervisor
        .publish(crate::wire::webrtc::rtc::recovery::RtcNetworkEvent::NetworkUnavailable);
    assert!(
        timeout(NO_REPLAY_WAIT, h.dispatch_outcomes.recv())
            .await
            .is_err(),
        "a consumed retained slot must not be replayed on a later turn"
    );
    assert!(
        h.signaling_rx.try_recv().is_err(),
        "the retained Answer must be delivered exactly once"
    );

    h.handle.close().await.expect("close answerer controller");
}

/// Stage 4B/4C: the lane pump is the single poll() consumer, covering every
/// DataChannelEvent — OnOpen/OnClose to the controller as LaneEvents, OnMessage
/// payloads to the InboundRouter (data plane); buffered-amount events are
/// ignored without stalling the pump.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lane_pump_routes_all_events_to_inbound() {
    use super::effects::test_support::scripted_data_channel;
    use crate::wire::webrtc::rtc::inbound::{InboundMessage, InboundRouter};
    use std::sync::Mutex as StdMutex;
    use webrtc::data_channel::{DataChannelEvent, RTCDataChannelMessage};

    let peer = test_actr_id(1);
    let received: std::sync::Arc<StdMutex<Vec<InboundMessage>>> =
        std::sync::Arc::new(StdMutex::new(Vec::new()));
    let received2 = received.clone();
    let inbound = std::sync::Arc::new(InboundRouter::new(std::sync::Arc::new(
        move |msg, _lease| {
            received2.lock().unwrap().push(msg);
        },
    )));
    let (lane_tx, mut lane_rx) = mpsc::channel(16);

    // The pump expects every DataChannel message to carry the 8-byte fragment
    // header (wire-compatible with 0.14). Frame the test payloads so the pump
    // can decode and reassemble them, then assert the stripped payloads.
    fn frame_payload(msg_id: u32, payload: &[u8]) -> bytes::BytesMut {
        use crate::transport::{FRAGMENT_HEADER_SIZE, encode_fragment_header};
        let mut buf = Vec::with_capacity(FRAGMENT_HEADER_SIZE + payload.len());
        encode_fragment_header(&mut buf, msg_id, 0, 1);
        buf.extend_from_slice(payload);
        bytes::BytesMut::from(&buf[..])
    }

    let msg1 = RTCDataChannelMessage {
        is_string: false,
        data: frame_payload(0, b"hello"),
    };
    let msg2 = RTCDataChannelMessage {
        is_string: false,
        data: frame_payload(1, &[0x01, 0x02]),
    };
    let channel = scripted_data_channel(
        "RPC_RELIABLE",
        vec![
            DataChannelEvent::OnOpen,
            DataChannelEvent::OnMessage(msg1),
            DataChannelEvent::OnBufferedAmountHigh,
            DataChannelEvent::OnBufferedAmountLow,
            DataChannelEvent::OnMessage(msg2),
            DataChannelEvent::OnClose,
        ],
    );

    let pump = tokio::spawn(super::session::lane_pump(
        1,
        LaneKind::RpcReliable,
        channel,
        super::session::LanePlumbing {
            peer_id: peer.clone(),
            lane_tx,
            inbound,
            inbound_generation: Arc::new(super::session::InboundGenerationGate::with_generation(1)),
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        tokio_util::sync::CancellationToken::new(),
        None,
    ));

    // The lane becomes Open, then Closed as the script plays out.
    let open = timeout(WAIT, lane_rx.recv())
        .await
        .expect("lane open event");
    assert!(matches!(
        open,
        Some(LaneEvent::Opened {
            generation: 1,
            lane: LaneKind::RpcReliable
        })
    ));
    let closed = timeout(WAIT, lane_rx.recv())
        .await
        .expect("lane close event");
    assert!(matches!(
        closed,
        Some(LaneEvent::Closed {
            generation: 1,
            lane: LaneKind::RpcReliable
        })
    ));

    // The pump exits after OnClose.
    timeout(WAIT, pump)
        .await
        .expect("pump should exit on close")
        .expect("pump panicked");

    // Inbound received both payloads in order, tagged with peer/generation/lane.
    let got = received.lock().unwrap();
    assert_eq!(got.len(), 2, "both messages routed to inbound");
    assert_eq!(got[0].peer, peer);
    assert_eq!(got[0].generation, 1);
    assert_eq!(got[0].lane, LaneKind::RpcReliable);
    assert_eq!(got[0].payload.as_ref(), b"hello");
    assert_eq!(got[1].payload.as_ref(), &[0x01, 0x02]);
}

/// The peer's first RTC proof with its final byte flipped, so the exchange
/// rejects it *after* the DTLS binding has already matched and the peer
/// identity is otherwise the expected one.
fn corrupted_peer_proof(local: &actr_protocol::ActrId, peer: &actr_protocol::ActrId) -> Vec<u8> {
    let super::authentication::ActrChannelCredentials::Fixture(identity) =
        super::authentication::ActrChannelCredentials::fixture(peer)
    else {
        unreachable!("fixture credentials");
    };
    let mut session = actr_relay_security::ActrChannelSession::new_rtc(
        &identity,
        &local.to_string_repr(),
        "peer-fingerprint",
        "local-fingerprint",
        crate::wire::relay::now_secs(),
    )
    .expect("peer RTC session");
    let mut record = session
        .start()
        .expect("peer proof")
        .expect("the peer initiates this RTC exchange");
    let last = record.len() - 1;
    record[last] ^= 0xff;
    record
}

/// A replacement whose proof is rejected must not become ready, and must not
/// disturb the generation currently carrying traffic. The DTLS lookup succeeds
/// here so the exchange genuinely starts. The previous version of this test
/// failed at that lookup instead, closing the lane before any proof was
/// exchanged, so it also passed against the pre-fix code that emitted `Opened`
/// as soon as the DataChannel opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lane_pump_withholds_opened_when_actr_authentication_fails() {
    use super::effects::test_support::{NoopSessionOps, scripted_data_channel};
    use webrtc::data_channel::{DataChannelEvent, RTCDataChannelMessage};

    let peer = test_actr_id(1);
    let local = test_actr_id(2);
    // Generation 0 is the working generation; generation 1 is the replacement.
    let gate = std::sync::Arc::new(super::session::InboundGenerationGate::with_generation(0));
    gate.register_security(1);
    let record = corrupted_peer_proof(&local, &peer);
    let mut frame = actr_relay_security::RTC_AUTH_FRAME_PREFIX.to_vec();
    frame.extend_from_slice(&record);
    let channel = scripted_data_channel(
        "RPC_RELIABLE",
        vec![
            DataChannelEvent::OnOpen,
            DataChannelEvent::OnMessage(RTCDataChannelMessage {
                is_string: false,
                data: bytes::BytesMut::from(&frame[..]),
            }),
        ],
    );
    let authentication = super::authentication::RtcAuthentication::new(
        super::authentication::ActrChannelCredentials::fixture(&local),
        std::sync::Arc::new(NoopSessionOps),
        peer.clone(),
        1,
    );
    let (lane_tx, mut lane_rx) = mpsc::channel(4);
    let pump = tokio::spawn(super::session::lane_pump(
        1,
        LaneKind::RpcReliable,
        channel,
        super::session::LanePlumbing {
            peer_id: peer,
            lane_tx,
            inbound: std::sync::Arc::new(
                crate::wire::webrtc::rtc::inbound::InboundRouter::discard(),
            ),
            inbound_generation: gate.clone(),
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        tokio_util::sync::CancellationToken::new(),
        Some(authentication),
    ));

    // The first event has to be the close. An `Opened` here is exactly the
    // pre-fix behavior, since nothing had verified the replacement yet.
    assert!(matches!(
        timeout(WAIT, lane_rx.recv())
            .await
            .expect("failed authentication closes the lane")
            .expect("lane event"),
        LaneEvent::Closed {
            generation: 1,
            lane: LaneKind::RpcReliable
        }
    ));
    timeout(WAIT, pump)
        .await
        .expect("pump exits after failed authentication")
        .expect("pump panicked");
    assert!(
        gate.security(1).verified_peer().is_none(),
        "a rejected proof publishes no verified context"
    );
    assert!(
        gate.security(0).verified_peer().is_some(),
        "the working generation stays verified and usable"
    );
}

/// The proof budget starts at `OnOpen`, not at the pump spawn. TURN setup takes
/// longer than the whole budget on slow runners, and charging ICE/DTLS/SCTP to
/// the proof closed the lane as soon as it opened, before the first frame could
/// be answered — the CI-only `turn_credential_rotation` timeouts.
#[tokio::test(start_paused = true)]
async fn lane_pump_budgets_authentication_from_the_lane_opening() {
    use super::effects::test_support::{NoopSessionOps, gated_recording_data_channel};
    use std::sync::Arc;
    use tokio::sync::Notify;

    let peer = test_actr_id(1);
    let local = test_actr_id(2);
    let gate = Arc::new(super::session::InboundGenerationGate::with_generation(0));
    gate.register_security(1);
    let open_gate = Arc::new(Notify::new());
    let channel = gated_recording_data_channel("RPC_RELIABLE", open_gate.clone());
    let authentication = super::authentication::RtcAuthentication::new(
        super::authentication::ActrChannelCredentials::fixture(&local),
        Arc::new(NoopSessionOps),
        peer.clone(),
        1,
    );
    let (lane_tx, mut lane_rx) = mpsc::channel(4);
    let pump = tokio::spawn(super::session::lane_pump(
        1,
        LaneKind::RpcReliable,
        channel.clone(),
        super::session::LanePlumbing {
            peer_id: peer,
            lane_tx,
            inbound: Arc::new(crate::wire::webrtc::rtc::inbound::InboundRouter::discard()),
            inbound_generation: gate,
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        tokio_util::sync::CancellationToken::new(),
        Some(authentication),
    ));

    // Let the pump arm its deadline, then spend longer than the entire proof
    // budget on connection setup before the DataChannel opens.
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    open_gate.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    assert!(
        !pump.is_finished(),
        "a slow open must not spend the proof budget before the lane opens"
    );
    assert!(
        lane_rx.try_recv().is_err(),
        "the lane stays up while the peer's proof is still outstanding"
    );
    pump.abort();
}

/// A late message from a recovering/retired generation must not reach the
/// workload just because its DataChannel pump is still draining. The gate is
/// set to a different generation to model an atomic replacement already being
/// authoritative.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lane_pump_rejects_message_from_non_sendable_generation() {
    use super::effects::test_support::scripted_data_channel;
    use crate::wire::webrtc::rtc::inbound::{InboundMessage, InboundRouter};
    use std::sync::Mutex as StdMutex;
    use webrtc::data_channel::{DataChannelEvent, RTCDataChannelMessage};

    let peer = test_actr_id(1);
    let received: std::sync::Arc<StdMutex<Vec<InboundMessage>>> =
        std::sync::Arc::new(StdMutex::new(Vec::new()));
    let received2 = received.clone();
    let inbound = std::sync::Arc::new(InboundRouter::new(std::sync::Arc::new(
        move |msg, _lease| {
            received2.lock().unwrap().push(msg);
        },
    )));
    let inbound_for_pump = inbound.clone();
    let (lane_tx, mut lane_rx) = mpsc::channel(4);
    let inbound_generation =
        std::sync::Arc::new(super::session::InboundGenerationGate::with_generation(2));
    inbound_generation.verify_for_test(1);
    let mut framed = Vec::new();
    crate::transport::encode_fragment_header(&mut framed, 7, 0, 1);
    framed.extend_from_slice(b"stale");
    let channel = scripted_data_channel(
        "RPC_RELIABLE",
        vec![
            DataChannelEvent::OnMessage(RTCDataChannelMessage {
                is_string: false,
                data: bytes::BytesMut::from(&framed[..]),
            }),
            DataChannelEvent::OnClose,
        ],
    );

    let pump = tokio::spawn(super::session::lane_pump(
        1,
        LaneKind::RpcReliable,
        channel,
        super::session::LanePlumbing {
            peer_id: peer,
            lane_tx,
            inbound: inbound_for_pump,
            inbound_generation,
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        tokio_util::sync::CancellationToken::new(),
        None,
    ));

    assert!(matches!(
        timeout(WAIT, lane_rx.recv())
            .await
            .expect("lane close event")
            .expect("lane close event present"),
        LaneEvent::Closed {
            generation: 1,
            lane: LaneKind::RpcReliable
        }
    ));
    timeout(WAIT, pump)
        .await
        .expect("pump should exit on close")
        .expect("pump panicked");
    assert!(
        received.lock().unwrap().is_empty(),
        "stale generation message must not reach the workload"
    );
    assert_eq!(inbound.dropped_messages(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lane_pump_releases_message_when_same_generation_becomes_sendable() {
    use super::effects::test_support::scripted_data_channel;
    use crate::wire::webrtc::rtc::inbound::{InboundMessage, InboundRouter};
    use std::sync::Mutex as StdMutex;
    use webrtc::data_channel::{DataChannelEvent, RTCDataChannelMessage};

    let peer = test_actr_id(1);
    let received: std::sync::Arc<StdMutex<Vec<InboundMessage>>> =
        std::sync::Arc::new(StdMutex::new(Vec::new()));
    let received2 = received.clone();
    let inbound = std::sync::Arc::new(InboundRouter::new(std::sync::Arc::new(
        move |msg, _lease| {
            received2.lock().unwrap().push(msg);
        },
    )));
    let gate = std::sync::Arc::new(super::session::InboundGenerationGate::new());
    gate.verify_for_test(1);
    let (lane_tx, mut lane_rx) = mpsc::channel(4);
    let mut framed = Vec::new();
    crate::transport::encode_fragment_header(&mut framed, 8, 0, 1);
    framed.extend_from_slice(b"recovering");
    let channel = scripted_data_channel(
        "RPC_RELIABLE",
        vec![
            DataChannelEvent::OnMessage(RTCDataChannelMessage {
                is_string: false,
                data: bytes::BytesMut::from(&framed[..]),
            }),
            DataChannelEvent::OnClose,
        ],
    );
    let cancellation = tokio_util::sync::CancellationToken::new();

    let pump = tokio::spawn(super::session::lane_pump(
        1,
        LaneKind::RpcReliable,
        channel,
        super::session::LanePlumbing {
            peer_id: peer,
            lane_tx,
            inbound,
            inbound_generation: gate.clone(),
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        cancellation,
        None,
    ));

    // Let the pump consume the message and enter the admission wait before
    // publishing the matching sendable generation.
    tokio::task::yield_now().await;
    gate.set(Some(1));

    assert!(matches!(
        timeout(WAIT, lane_rx.recv())
            .await
            .expect("lane close event")
            .expect("lane close event present"),
        LaneEvent::Closed {
            generation: 1,
            lane: LaneKind::RpcReliable
        }
    ));
    timeout(WAIT, pump)
        .await
        .expect("pump should exit on close")
        .expect("pump panicked");
    assert_eq!(received.lock().unwrap().len(), 1);
    assert_eq!(received.lock().unwrap()[0].payload.as_ref(), b"recovering");
}

#[tokio::test(flavor = "current_thread")]
async fn lane_pump_admission_deadline_is_shared_across_stale_messages() {
    use super::effects::test_support::scripted_data_channel;
    use crate::wire::webrtc::rtc::inbound::InboundRouter;
    use webrtc::data_channel::{DataChannelEvent, RTCDataChannelMessage};

    tokio::time::pause();
    let peer = test_actr_id(1);
    let inbound = std::sync::Arc::new(InboundRouter::discard());
    let gate = std::sync::Arc::new(super::session::InboundGenerationGate::new());
    gate.verify_for_test(1);
    let (lane_tx, mut lane_rx) = mpsc::channel(4);

    fn stale_frame(msg_id: u32) -> RTCDataChannelMessage {
        let mut framed = Vec::new();
        crate::transport::encode_fragment_header(&mut framed, msg_id, 0, 1);
        framed.extend_from_slice(b"stale");
        RTCDataChannelMessage {
            is_string: false,
            data: bytes::BytesMut::from(&framed[..]),
        }
    }

    let channel = scripted_data_channel(
        "RPC_RELIABLE",
        vec![
            DataChannelEvent::OnMessage(stale_frame(9)),
            DataChannelEvent::OnMessage(stale_frame(10)),
            DataChannelEvent::OnClose,
        ],
    );
    let pump = tokio::spawn(super::session::lane_pump(
        1,
        LaneKind::RpcReliable,
        channel,
        super::session::LanePlumbing {
            peer_id: peer,
            lane_tx,
            inbound: inbound.clone(),
            inbound_generation: gate,
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        tokio_util::sync::CancellationToken::new(),
        None,
    ));

    // The first stale message arms the one 10-second lane/generation window.
    // After it expires, the second message must be rejected immediately so
    // the queued close event is not held behind another 10-second wait.
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(10) + Duration::from_millis(1)).await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(matches!(
        lane_rx.try_recv(),
        Ok(LaneEvent::Closed {
            generation: 1,
            lane: LaneKind::RpcReliable
        })
    ));
    pump.await.expect("pump panicked");
    assert_eq!(inbound.dropped_messages(), 2);
}

/// R7/item 11: `session.close()` explicitly calls each owned
/// `DataChannel::close()` (RFC work item 11: "Shutdown explicitly calls each
/// `DataChannel::close()`") and cancels the pump tasks registered in its
/// JoinSet. The pump stops consuming events after close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_close_explicitly_closes_owned_channels_and_cancels_pumps() {
    use super::effects::test_support::recording_data_channel;
    use std::sync::atomic::Ordering;

    let peer = test_actr_id(1);
    let ops: Arc<dyn SessionOps> = Arc::new(super::effects::test_support::NoopSessionOps);
    let mut session = super::session::PeerConnectionSession::new(1, ops);

    // Register two channels with close-call counters.
    let ch_reliable = recording_data_channel("RPC_RELIABLE");
    let ch_signal = recording_data_channel("RPC_SIGNAL");
    let (lane_tx, mut lane_rx) = mpsc::channel(16);
    let inbound = std::sync::Arc::new(crate::wire::webrtc::rtc::inbound::InboundRouter::discard());
    let (task_started_tx, task_started_rx) = tokio::sync::oneshot::channel();
    let (task_dropped_tx, task_dropped_rx) = tokio::sync::oneshot::channel();
    session.spawn_task(async move {
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let _signal = DropSignal(Some(task_dropped_tx));
        let _ = task_started_tx.send(());
        std::future::pending::<()>().await;
    });
    task_started_rx.await.expect("session task did not start");

    session.register_channel(
        LaneKind::RpcReliable,
        ch_reliable.clone(),
        super::session::LanePlumbing {
            peer_id: peer.clone(),
            lane_tx: lane_tx.clone(),
            inbound: inbound.clone(),
            inbound_generation: Arc::new(super::session::InboundGenerationGate::with_generation(1)),
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        None,
    );
    session.register_channel(
        LaneKind::RpcSignal,
        ch_signal.clone(),
        super::session::LanePlumbing {
            peer_id: peer.clone(),
            lane_tx,
            inbound,
            inbound_generation: Arc::new(super::session::InboundGenerationGate::with_generation(1)),
            reassembly_limits: crate::transport::ReassemblyLimits::default(),
        },
        None,
    );

    // Both pumps report OnOpen.
    for _ in 0..2 {
        let event = timeout(WAIT, lane_rx.recv())
            .await
            .expect("lane open event");
        assert!(matches!(event, Some(LaneEvent::Opened { .. })));
    }

    // Close the session: must explicitly close each channel and abort pumps.
    session.close().await.expect("session close");
    task_dropped_rx
        .await
        .expect("session.close() returned before its owned tasks converged");

    assert_eq!(
        ch_reliable.close_calls.load(Ordering::SeqCst),
        1,
        "session.close() must explicitly call DataChannel::close() on RpcReliable"
    );
    assert_eq!(
        ch_signal.close_calls.load(Ordering::SeqCst),
        1,
        "session.close() must explicitly call DataChannel::close() on RpcSignal"
    );
}

// ── S5-1: RecoverySupervisor broadcast → controller ──────────────────────────

#[tokio::test]
async fn network_event_broadcast_reaches_controller_and_bumps_revision() {
    use crate::wire::webrtc::rtc::recovery::RtcNetworkEvent;

    // The harness creates its own supervisor; we publish to it and verify the
    // controller's snapshot revision bumps (the reducer increments
    // `network_events_received` and bumps the revision on every NetworkEvent).
    let harness = spawn_harness(99);
    let before = harness.handle.snapshot().revision;

    assert_eq!(
        harness
            ._supervisor
            .publish(RtcNetworkEvent::NetworkUnavailable),
        1,
        "exactly one controller is subscribed"
    );

    // The controller's event loop selects on the broadcast receiver and feeds
    // the event to the reducer; the reducer bumps the revision.
    let snap = tokio::time::timeout(WAIT, async {
        loop {
            let s = harness.handle.snapshot();
            if s.revision > before {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("snapshot revision bumped after network event broadcast");

    assert!(snap.revision > before);
    // Clean up: drop the handle so the controller exits.
    harness.handle.close().await.unwrap();
}

// ── S6-2: media topology (add/remove track) + renegotiation ────────────────

/// Drive the harness through the offerer flow to Sendable; returns the build
/// handler's mailbox for driving further driver events.
async fn drive_to_sendable(h: &mut Harness) -> crate::wire::webrtc::rtc::events::PeerEventMailbox {
    drive_to_sendable_with_session(h, Arc::new(FakeSessionOps)).await
}

/// Like [`drive_to_sendable`], completing the build with a caller-chosen
/// session so inline-operation timeout branches can be driven deterministically.
async fn drive_to_sendable_with_session(
    h: &mut Harness,
    session: Arc<dyn SessionOps>,
) -> crate::wire::webrtc::rtc::events::PeerEventMailbox {
    h.handle.connect().await.expect("send connect");
    assign_role(h, true).await;
    let build = next_build(h).await;
    let handler = build.handler.clone();
    complete_build(build, Ok(session));

    // Consume the initial offer, answer it, connect transport, open anchor.
    let dispatch = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("initial offer")
        .expect("signaling closed");
    assert!(matches!(&dispatch.message, SignalingMessage::Offer { .. }));
    h.handle
        .apply_remote_description(desc(RTCSdpType::Answer))
        .await
        .expect("send answer");
    handler
        .mailbox()
        .try_publish(PeerDriverEvent::PeerConnectionStateChanged {
            generation: 1,
            state: RTCPeerConnectionState::Connected,
        });
    h.lane_tx
        .send(LaneEvent::Opened {
            generation: 1,
            lane: LaneKind::RpcReliable,
        })
        .await
        .expect("send lane open");
    await_snapshot(h, "sendable", |s| s.sendable).await;
    handler.mailbox()
}

#[tokio::test]
async fn lagged_network_receiver_expires_sendability_and_recovers_from_retained_tail() {
    use crate::wire::webrtc::rtc::recovery::{NETWORK_EVENT_CAPACITY, RtcNetworkEvent};

    let mut h = spawn_harness(100);
    let _mailbox = drive_to_sendable(&mut h).await;

    // This test uses the current-thread runtime and does not await while
    // publishing, so the controller cannot drain the broadcast queue. Evict
    // the leading NetworkUnavailable edge and retain NetworkAvailable facts.
    h._supervisor.publish(RtcNetworkEvent::NetworkUnavailable);
    for _ in 0..NETWORK_EVENT_CAPACITY + 10 {
        h._supervisor.publish(RtcNetworkEvent::NetworkAvailable);
    }

    let dispatch = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("ICE restart offer after lag recovery")
        .expect("signaling closed");
    assert!(
        matches!(&dispatch.message, SignalingMessage::IceRestartOffer { .. }),
        "expected an ICE restart offer, got {:?}",
        dispatch.message
    );
    assert_eq!(h.handle.snapshot().pc_generation, 1);

    h.handle.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn add_track_on_active_session_returns_sender() {
    let mut h = spawn_harness(1);
    let _mailbox = drive_to_sendable(&mut h).await;

    let track =
        Arc::new(crate::wire::webrtc::rtc::media::test_support::FakeTrackLocal::new("local-video"));
    let sender = h
        .handle
        .add_track(track)
        .await
        .expect("add_track on the active session");
    assert_eq!(
        sender.id(),
        rtc::rtp_transceiver::RTCRtpSenderId::from(1usize)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn add_track_without_active_session_is_not_ready() {
    let h = spawn_harness(2);
    let track =
        Arc::new(crate::wire::webrtc::rtc::media::test_support::FakeTrackLocal::new("local-video"));
    let err = h
        .handle
        .add_track(track)
        .await
        .err()
        .expect("add_track without a session must fail");
    assert!(err.contains("not ready"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_track_after_add_succeeds() {
    let mut h = spawn_harness(3);
    let _mailbox = drive_to_sendable(&mut h).await;

    let track =
        Arc::new(crate::wire::webrtc::rtc::media::test_support::FakeTrackLocal::new("local-video"));
    let sender = h.handle.add_track(track).await.expect("add track");
    h.handle
        .remove_track(sender)
        .await
        .expect("remove_track on the active session");
}

/// S6-2: track add/remove serializes renegotiation through the controller —
/// after a topology change, the driver's NegotiationNeeded produces exactly
/// one new offer on the signaling channel (offerer, sendable).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn negotiation_needed_after_topology_change_produces_one_offer() {
    let mut h = spawn_harness(4);
    let mailbox = drive_to_sendable(&mut h).await;

    let track =
        Arc::new(crate::wire::webrtc::rtc::media::test_support::FakeTrackLocal::new("local-video"));
    h.handle.add_track(track).await.expect("add track");

    // The driver fires NegotiationNeeded for the new track; the controller
    // must emit exactly one renegotiation offer.
    mailbox.try_publish(PeerDriverEvent::NegotiationNeeded { generation: 1 });
    let dispatch = timeout(WAIT, h.signaling_rx.recv())
        .await
        .expect("renegotiation offer")
        .expect("signaling closed");
    assert_eq!(dispatch.peer, test_actr_id(4));
    assert!(
        matches!(&dispatch.message, SignalingMessage::Offer { .. }),
        "expected a renegotiation offer, got {:?}",
        dispatch.message
    );
}

// ── inline-operation timeouts (S6: the controller's sole task must never hang) ──

/// A session whose selected inline operations never complete, so the
/// controller's inline-operation timeout branches fire deterministically.
struct HangingOps {
    hang_track_mutation: bool,
    hang_remove_track: bool,
    hang_create_data_channel: bool,
}

#[async_trait]
impl SessionOps for HangingOps {
    async fn create_offer(&self) -> Result<RTCSessionDescription, RtcError> {
        Ok(desc(RTCSdpType::Offer))
    }
    async fn create_answer(&self) -> Result<RTCSessionDescription, RtcError> {
        Ok(desc(RTCSdpType::Answer))
    }
    async fn set_local_description(&self, _d: RTCSessionDescription) -> Result<(), RtcError> {
        Ok(())
    }
    async fn set_remote_description(&self, _d: RTCSessionDescription) -> Result<(), RtcError> {
        Ok(())
    }
    async fn add_ice_candidate(&self, _c: RTCIceCandidateInit) -> Result<(), RtcError> {
        Ok(())
    }
    async fn restart_ice(&self) -> Result<(), RtcError> {
        Ok(())
    }
    async fn set_configuration(&self, _config: RTCConfiguration) -> Result<(), RtcError> {
        Ok(())
    }
    async fn create_data_channel(
        &self,
        label: &str,
        _init: webrtc::data_channel::RTCDataChannelInit,
    ) -> Result<Arc<dyn super::adapter::LaneDataChannel>, RtcError> {
        if self.hang_create_data_channel {
            std::future::pending().await
        } else {
            Ok(super::effects::test_support::fake_data_channel(label))
        }
    }
    async fn add_track(
        &self,
        _track: Arc<dyn webrtc::media_stream::track_local::TrackLocal>,
    ) -> Result<Arc<dyn ActrRtpSender>, RtcError> {
        if self.hang_track_mutation {
            std::future::pending().await
        } else {
            Ok(Arc::new(
                crate::wire::webrtc::rtc::media::test_support::FakeRtpSender::new(1),
            ))
        }
    }
    async fn remove_track(&self, _sender: &Arc<dyn ActrRtpSender>) -> Result<(), RtcError> {
        if self.hang_remove_track {
            std::future::pending().await
        } else {
            Ok(())
        }
    }
    async fn get_senders(&self) -> Vec<Arc<dyn ActrRtpSender>> {
        Vec::new()
    }
    async fn get_stats(&self) -> webrtc::peer_connection::RTCStatsReport {
        Default::default()
    }
    async fn close(&self) -> Result<(), RtcError> {
        Ok(())
    }
}

/// A track mutation that never completes must answer with the timeout error,
/// retire the possibly half-mutated generation, and leave the controller
/// responsive to Close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn add_track_timeout_fails_negotiation_and_keeps_controller_responsive() {
    let mut h = spawn_harness(300);
    let _mailbox = drive_to_sendable_with_session(
        &mut h,
        Arc::new(HangingOps {
            hang_track_mutation: true,
            hang_remove_track: false,
            hang_create_data_channel: false,
        }),
    )
    .await;

    let track =
        Arc::new(crate::wire::webrtc::rtc::media::test_support::FakeTrackLocal::new("stuck-video"));
    let err = timeout(WAIT, h.handle.add_track(track))
        .await
        .expect("add_track must answer within the inline budget")
        .map(|_sender| ())
        .expect_err("a timed-out add_track must fail");
    assert!(err.contains("timed out"), "unexpected error: {err}");

    // webrtc 0.20.3 may have committed the transceiver change before the
    // cancelled await point; the session must be invalidated and a
    // replacement generation built rather than soft-recovered in place.
    await_snapshot(&h, "generation retired after mutation timeout", |s| {
        s.pc_generation > 1
    })
    .await;
    let _replacement_build = timeout(WAIT, h.builds.recv())
        .await
        .expect("hard recovery must request a replacement session build");

    timeout(WAIT, h.handle.close())
        .await
        .expect("controller must stay responsive to Close")
        .expect("close must succeed after a mutation timeout");
}

/// A readiness anchor lane that never opens times out the inline creation,
/// terminates the never-connected attempt, and leaves the controller
/// responsive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readiness_lane_timeout_fails_attempt_and_controller_stays_responsive() {
    let mut h = spawn_harness(301);
    h.handle.connect().await.expect("send connect");
    assign_role(&mut h, true).await;
    let build = next_build(&mut h).await;
    complete_build(
        build,
        Ok(Arc::new(HangingOps {
            hang_track_mutation: false,
            hang_remove_track: false,
            hang_create_data_channel: true,
        })),
    );

    await_snapshot(&h, "attempt failed after lane-creation timeout", |s| {
        s.unavailable_reason.is_some()
    })
    .await;

    timeout(WAIT, h.handle.close())
        .await
        .expect("controller must stay responsive to Close")
        .expect("close must succeed after a lane-creation timeout");
}

/// A remove_track that never completes follows the same contract: timeout
/// error with the generation, hard recovery, and a responsive controller.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_track_timeout_fails_negotiation_and_keeps_controller_responsive() {
    let mut h = spawn_harness(302);
    let _mailbox = drive_to_sendable_with_session(
        &mut h,
        Arc::new(HangingOps {
            hang_track_mutation: false,
            hang_remove_track: true,
            hang_create_data_channel: false,
        }),
    )
    .await;

    let track = Arc::new(
        crate::wire::webrtc::rtc::media::test_support::FakeTrackLocal::new("stuck-remove"),
    );
    let sender = h.handle.add_track(track).await.expect("add still works");
    let err = timeout(WAIT, h.handle.remove_track(sender))
        .await
        .expect("remove_track must answer within the inline budget")
        .expect_err("a timed-out remove_track must fail");
    assert!(err.contains("timed out"), "unexpected error: {err}");

    await_snapshot(&h, "generation retired after remove timeout", |s| {
        s.pc_generation > 1
    })
    .await;
    let _replacement_build = timeout(WAIT, h.builds.recv())
        .await
        .expect("hard recovery must request a replacement session build");

    timeout(WAIT, h.handle.close())
        .await
        .expect("controller must stay responsive to Close")
        .expect("close must succeed after a remove timeout");
}
