//! RPC correlation - matches in-flight request_ids with waiting callers
//!
//! Shared building block for every pending-request map in the crate:
//! `HostTransport` (intra-process, no per-entry metadata) and the
//! out-of-process family (`PeerGate` / wire gates, keyed with the target
//! `ActrId` so entries can be swept when a peer disconnects).
//!
//! Registration returns an RAII [`PendingRpc`] guard: dropping the guard
//! removes the map entry, so every early-return path of a caller (send
//! failure, timeout, cancellation) cleans up without manual bookkeeping.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use actr_framework::Bytes;
use actr_protocol::{ActrError, ActrId, ActrResult, ErrorResponse, RpcEnvelope};
use tokio::sync::oneshot;

use crate::lifecycle::{IncomingCaller, IncomingDispatchRequest, IncomingGuard};

use super::{VerifiedPeerContext, wire_handle::WireIdentity};

type PendingMap<M> = Arc<Mutex<HashMap<String, Entry<M>>>>;

/// The shared peer-RPC pending map: `request_id` → target `ActrId` + response
/// sender. Replaces the hand-rolled `RwLock<HashMap<...>>` the peer gates used
/// to pass around: same metadata (the target `ActrId`, swept on peer
/// disconnect), but registration is RAII so a dropped caller future removes
/// its own entry (#390).
pub(crate) type PendingRequestsMap = Arc<RpcCorrelation<ActrId>>;

/// Correlates in-flight request_ids with waiting callers.
///
/// INVARIANT: the internal `std::sync::Mutex` is only held for synchronous
/// map operations (insert/remove/len) and `oneshot::Sender::send` (which is
/// sync); it must never be held across an `.await`. Keep the mutex private
/// so all access is funneled through this module.
pub(crate) struct RpcCorrelation<M> {
    inner: PendingMap<M>,
    incoming_guard: RwLock<Option<Arc<dyn IncomingGuard>>>,
}

struct Entry<M> {
    meta: M,
    tx: oneshot::Sender<ActrResult<Bytes>>,
    delivery: PendingDeliveryState,
    expected_channel: Option<Arc<VerifiedPeerContext>>,
}

impl<M> Entry<M> {
    fn accepts_response(&self, ingress: Option<&VerifiedPeerContext>) -> bool {
        self.expected_channel
            .as_deref()
            .is_none_or(|expected| Some(expected) == ingress)
    }
}

/// Delivery phase recorded for a pending outbound operation.
///
/// A pending response is registered before the physical send so a fast response
/// cannot race registration.  Recovery cleanup must therefore distinguish an
/// operation that is still waiting for a route from one whose bytes were
/// accepted by a concrete wire.  The map mutex serializes these transitions
/// with cleanup and response completion; no operation may be failed merely
/// because a route generation changed before submission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PendingDelivery {
    /// No concrete wire has accepted the operation yet.  The send path may
    /// continue on a replacement route under the same logical request ID.
    #[default]
    AwaitingSend,
    /// The local wire accepted the operation.  A matching route replacement
    /// may surface an uncertain-delivery result, but must not replay it.
    Submitted,
}

#[derive(Default)]
struct PendingDeliveryState {
    phase: PendingDelivery,
    wire_identity: Option<WireIdentity>,
}

/// Result of attempting to complete a pending request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CompleteOutcome {
    /// A waiting caller was found and woken (it may have gone away, in
    /// which case the oneshot send fails silently - same as before).
    Completed,
    /// The response has no eligible pending entry, or its sender differs
    /// from the registered target.
    Orphan,
}

impl<M> Default for RpcCorrelation<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M> RpcCorrelation<M> {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            incoming_guard: RwLock::new(None),
        }
    }

    pub(crate) fn set_incoming_guard(&self, guard: Option<Arc<dyn IncomingGuard>>) {
        *self
            .incoming_guard
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = guard;
    }

    /// Insert a pending entry; the returned guard removes it on Drop unless
    /// a completer consumed it first.
    ///
    /// A duplicate request_id overwrites the previous entry (the old caller
    /// observes "Response channel closed") - request ids are uuid v4, so a
    /// collision indicates a caller bug worth surfacing in the logs.
    pub(crate) fn register(&self, request_id: impl Into<String>, meta: M) -> PendingRpc<M> {
        self.register_on_channel(request_id, meta, None)
    }

    pub(crate) fn register_on_channel(
        &self,
        request_id: impl Into<String>,
        meta: M,
        expected_channel: Option<Arc<VerifiedPeerContext>>,
    ) -> PendingRpc<M> {
        let request_id = request_id.into();
        let (tx, rx) = oneshot::channel();
        let previous = lock_ignore_poison(&self.inner)
            .insert(
                request_id.clone(),
                Entry {
                    meta,
                    tx,
                    delivery: PendingDeliveryState::default(),
                    expected_channel,
                },
            )
            .is_some();
        if previous {
            tracing::warn!(
                request_id = %request_id,
                "rpc.pending_overwritten: duplicate request_id registered; previous caller will see a closed response channel"
            );
        }
        PendingRpc {
            map: self.inner.clone(),
            request_id,
            rx: Some(rx),
        }
    }

    /// Mark a pending operation as locally submitted on the selected wire.
    ///
    /// Returns `false` when the entry was already completed/failed/removed or
    /// when it had already been marked submitted.  The operation owner may
    /// still await its response in the latter cases; the return value is only
    /// an observation of the race with cleanup.
    pub(crate) fn mark_submitted(
        &self,
        request_id: &str,
        wire_identity: Option<WireIdentity>,
    ) -> bool {
        let mut map = lock_ignore_poison(&self.inner);
        let Some(entry) = map.get_mut(request_id) else {
            return false;
        };
        if entry.delivery.phase != PendingDelivery::AwaitingSend {
            return false;
        }
        entry.delivery.phase = PendingDelivery::Submitted;
        entry.delivery.wire_identity = wire_identity;
        true
    }

    /// Remove only submitted entries whose route identity matches `route_pred`.
    ///
    /// Recovery events may race with an operation's first physical send.  An
    /// `AwaitingSend` entry is intentionally left in the map so its send task
    /// can join the replacement route.  The error factory receives the
    /// operation ID and selected route identity so callers can surface an
    /// explicit uncertain-delivery result instead of a retryable
    /// `ConnectionNotReady`.
    pub(crate) fn fail_submitted_where(
        &self,
        mut pred: impl FnMut(&M) -> bool,
        mut route_pred: impl FnMut(Option<&WireIdentity>) -> bool,
        mut err: impl FnMut(&str, Option<&WireIdentity>) -> ActrError,
    ) -> usize {
        let mut map = lock_ignore_poison(&self.inner);
        let matching: Vec<String> = map
            .iter()
            .filter(|(_, entry)| {
                entry.delivery.phase == PendingDelivery::Submitted
                    && pred(&entry.meta)
                    && route_pred(entry.delivery.wire_identity.as_ref())
            })
            .map(|(id, _)| id.clone())
            .collect();

        for request_id in &matching {
            if let Some(entry) = map.remove(request_id) {
                let identity = entry.delivery.wire_identity.as_ref();
                let _ = entry.tx.send(Err(err(request_id, identity)));
            }
        }
        matching.len()
    }

    /// Wake the waiting caller with `result`. Returns `Orphan` when no entry
    /// exists; the caller decides how to log that (or uses
    /// [`complete_from_envelope`](Self::complete_from_envelope) for the
    /// standard inbound-response policy).
    pub(crate) fn complete(&self, request_id: &str, result: ActrResult<Bytes>) -> CompleteOutcome {
        self.complete_if(request_id, result, None, |_| true)
    }

    /// Complete only when the pending entry still accepts both the response's
    /// ingress channel generation and `matches`'s metadata predicate.
    fn complete_if(
        &self,
        request_id: &str,
        result: ActrResult<Bytes>,
        ingress: Option<&VerifiedPeerContext>,
        matches: impl FnOnce(&M) -> bool,
    ) -> CompleteOutcome {
        let mut pending = lock_ignore_poison(&self.inner);
        if !pending
            .get(request_id)
            .is_some_and(|entry| entry.accepts_response(ingress) && matches(&entry.meta))
        {
            return CompleteOutcome::Orphan;
        }
        let entry = pending.remove(request_id).expect("matched pending request");
        let _ = entry.tx.send(result);
        CompleteOutcome::Completed
    }

    /// In-process inbound-response path:
    /// converts the envelope's `(payload, error)` pair via
    /// [`envelope_response_to_result`], then completes. On `Orphan` emits
    /// the crate-standard warn (`rpc.orphan_response_dropped`) with
    /// request_id / peer / route_key; `peer` is only evaluated on that
    /// drop path.
    pub(crate) async fn complete_from_envelope(
        &self,
        envelope: RpcEnvelope,
        caller: Option<IncomingCaller<'_>>,
        peer: impl FnOnce() -> String,
    ) -> CompleteOutcome {
        self.complete_from_envelope_matching(envelope, caller, None, |_| true, peer)
            .await
    }

    async fn complete_from_envelope_matching(
        &self,
        envelope: RpcEnvelope,
        caller: Option<IncomingCaller<'_>>,
        peer_context: Option<Arc<VerifiedPeerContext>>,
        matches: impl Fn(&M) -> bool,
        peer: impl FnOnce() -> String,
    ) -> CompleteOutcome {
        let ingress = peer_context.as_deref();
        let channel_mismatch = lock_ignore_poison(&self.inner)
            .get(&envelope.request_id)
            .is_some_and(|entry| !entry.accepts_response(ingress));
        if channel_mismatch {
            tracing::debug!(
                request_id = %envelope.request_id,
                "response arrived on a different Actr channel generation"
            );
            return CompleteOutcome::Orphan;
        }
        let peer_mismatch = lock_ignore_poison(&self.inner)
            .get(&envelope.request_id)
            .is_some_and(|entry| !matches(&entry.meta));
        if peer_mismatch {
            tracing::warn!(
                request_id = %envelope.request_id,
                peer = %peer(),
                "rpc.unexpected_peer_response_dropped: response sender does not match the pending peer"
            );
            return CompleteOutcome::Orphan;
        }
        let guard = self
            .incoming_guard
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(guard) = guard
            && let Err(error) = guard
                .check(
                    IncomingDispatchRequest::new(&envelope, caller)
                        .with_peer_context(peer_context.clone()),
                )
                .await
        {
            // A rejected response must never release its payload to the guest.
            // Wake the caller with the authorization error instead of leaving a
            // pending request alive until its transport deadline.
            return self.complete_if(
                &envelope.request_id,
                Err(error.into_actr_error()),
                ingress,
                matches,
            );
        }
        let RpcEnvelope {
            request_id,
            route_key,
            payload,
            error,
            ..
        } = envelope;
        let result = envelope_response_to_result(payload, error);
        // Authorization and channel checks can yield while the pending entry is replaced.
        let outcome = self.complete_if(&request_id, result, ingress, matches);
        if outcome == CompleteOutcome::Orphan {
            tracing::warn!(
                request_id = %request_id,
                peer = %peer(),
                route_key = %route_key,
                "rpc.orphan_response_dropped: envelope marked Response has no pending request; dropping (late reply or peer-mislabeled request)"
            );
        }
        outcome
    }

    /// Remove-and-fail every entry whose metadata matches the predicate
    /// (peer-disconnect sweep). Returns the number of entries removed.
    /// Number of in-flight entries.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn len(&self) -> usize {
        lock_ignore_poison(&self.inner).len()
    }
}

impl RpcCorrelation<ActrId> {
    pub(crate) async fn complete_from_envelope_with_context(
        &self,
        envelope: RpcEnvelope,
        caller: Option<IncomingCaller<'_>>,
        peer_context: Option<Arc<VerifiedPeerContext>>,
        peer: impl FnOnce() -> String,
    ) -> CompleteOutcome {
        self.complete_from_envelope_matching(
            envelope,
            caller,
            peer_context,
            |target| caller.is_some_and(|(sender, _)| sender == target),
            peer,
        )
        .await
    }
}

/// RAII guard for one pending request.
///
/// Dropping the guard removes the map entry, so callers that bail out
/// before (or while) waiting never leak an entry. Completion via
/// [`RpcCorrelation::complete`] removes the entry first; the guard's later
/// Drop is then a no-op.
pub(crate) struct PendingRpc<M> {
    map: PendingMap<M>,
    request_id: String,
    rx: Option<oneshot::Receiver<ActrResult<Bytes>>>,
}

impl<M> PendingRpc<M> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Wait for the response without resetting the caller's deadline. The
    /// owner wraps setup, send, and this receive in one absolute budget.
    pub(crate) async fn recv(mut self) -> ActrResult<Bytes> {
        let rx = self
            .rx
            .take()
            .expect("PendingRpc receiver is consumed exactly once");
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(ActrError::Unavailable("Response channel closed".into())),
        }
    }

    /// Detach the receiver from the guard: the entry then stays in the map
    /// until completed or swept. Test-only - in production this reintroduces
    /// the leak the guard exists to prevent.
    #[cfg(any(test, feature = "test-utils"))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn into_receiver(mut self) -> oneshot::Receiver<ActrResult<Bytes>> {
        let rx = self
            .rx
            .take()
            .expect("PendingRpc receiver is consumed exactly once");
        // Forget the guard so its Drop does not remove the live entry.
        std::mem::forget(self);
        rx
    }
}

impl<M> Drop for PendingRpc<M> {
    fn drop(&mut self) {
        lock_ignore_poison(&self.map).remove(&self.request_id);
    }
}

/// Centralized `(payload, error)` -> `ActrResult` conversion for inbound
/// response envelopes, reconstructing the precise `ActrError` variant from
/// the wire code.
pub(crate) fn envelope_response_to_result(
    payload: Option<Bytes>,
    error: Option<ErrorResponse>,
) -> ActrResult<Bytes> {
    match (payload, error) {
        (Some(payload), None) => Ok(payload),
        (None, Some(error)) => Err(crate::lifecycle::node::wire_code_to_actr_error(
            error.code,
            error.message,
        )),
        _ => Err(ActrError::DecodeFailure(
            "Invalid RpcEnvelope: payload and error fields inconsistent".to_string(),
        )),
    }
}

/// The maps guarded here hold plain sender handles; a panic while holding
/// the lock cannot leave them logically inconsistent, so recover the guard
/// instead of propagating the poison (mandatory in `Drop`, where a second
/// panic would abort).
fn lock_ignore_poison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retired_generation_cannot_complete_a_pending_session_call() {
        let correlation = RpcCorrelation::new();
        let retired = Arc::new(crate::transport::secure_channel::test_context(1));
        let current = Arc::new(crate::transport::secure_channel::test_context(2));
        let pending = correlation.register_on_channel("request", (), Some(current.clone()));
        let response = RpcEnvelope {
            request_id: "request".into(),
            payload: Some(Bytes::from_static(b"response")),
            ..Default::default()
        };
        for ingress in [Some(retired), None] {
            assert_eq!(
                correlation
                    .complete_from_envelope_matching(
                        response.clone(),
                        None,
                        ingress,
                        |_| true,
                        String::new
                    )
                    .await,
                CompleteOutcome::Orphan
            );
            assert_eq!(correlation.len(), 1);
        }
        assert_eq!(
            correlation
                .complete_from_envelope_matching(
                    response,
                    None,
                    Some(current),
                    |_| true,
                    String::new
                )
                .await,
            CompleteOutcome::Completed
        );
        assert_eq!(
            pending.recv().await.unwrap(),
            Bytes::from_static(b"response")
        );
    }

    #[tokio::test]
    async fn guard_drop_removes_entry() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let pending = correlation.register("req-1", ());
        assert_eq!(pending.request_id(), "req-1");
        assert_eq!(correlation.len(), 1);
        drop(pending);
        assert_eq!(correlation.len(), 0);
        assert_eq!(
            correlation.complete("req-1", Ok(Bytes::from_static(b"late"))),
            CompleteOutcome::Orphan
        );
    }

    #[tokio::test]
    async fn complete_before_drop_wins() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let pending = correlation.register("req-1", ());
        assert_eq!(
            correlation.complete("req-1", Ok(Bytes::from_static(b"resp"))),
            CompleteOutcome::Completed
        );
        assert_eq!(correlation.len(), 0);
        let result = pending.recv().await;
        assert_eq!(result.unwrap(), Bytes::from_static(b"resp"));
        assert_eq!(correlation.len(), 0);
    }

    #[tokio::test]
    async fn cancelled_recv_empties_map() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let pending = correlation.register("req-1", ());
        let waiting = tokio::spawn(pending.recv());
        tokio::task::yield_now().await;
        assert_eq!(correlation.len(), 1);

        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        assert_eq!(correlation.len(), 0);
    }

    #[tokio::test]
    async fn recv_resolves_on_complete() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let pending = correlation.register("req-1", ());
        assert_eq!(
            correlation.complete("req-1", Err(ActrError::NotFound("x".into()))),
            CompleteOutcome::Completed
        );
        let err = pending.recv().await.unwrap_err();
        assert!(matches!(err, ActrError::NotFound(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn orphan_complete_returns_orphan() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        assert_eq!(
            correlation.complete("never-registered", Ok(Bytes::new())),
            CompleteOutcome::Orphan
        );
    }

    #[tokio::test]
    async fn duplicate_register_overwrites_previous_entry() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let first = correlation.register("req-1", ());
        let second = correlation.register("req-1", ());
        assert_eq!(correlation.len(), 1);

        // The first caller's sender was dropped by the overwrite.
        let err = first.recv().await.unwrap_err();
        assert!(matches!(err, ActrError::Unavailable(_)), "got {err:?}");
        // The first guard's Drop already ran (recv consumed it) and removed
        // the entry by id; the overwrite-then-stale-drop race is accepted
        // for uuid v4 ids and observable via the overwrite warn.
        assert_eq!(correlation.len(), 0);
        drop(second);
    }

    #[tokio::test]
    async fn fail_submitted_where_keeps_awaiting_send_entries() {
        let correlation: RpcCorrelation<u8> = RpcCorrelation::new();
        let awaiting = correlation.register("awaiting", 1);
        let submitted = correlation.register("submitted", 1);

        assert!(correlation.mark_submitted("submitted", None));
        assert!(!correlation.mark_submitted("missing", None));

        let removed = correlation.fail_submitted_where(
            |meta| *meta == 1,
            |_| true,
            |request_id, _| ActrError::DeliveryUncertain {
                operation_id: request_id.to_string(),
                cause: "route replaced".to_string(),
            },
        );
        assert_eq!(removed, 1);
        assert_eq!(correlation.len(), 1);

        let error = submitted.recv().await.unwrap_err();
        assert!(matches!(
            error,
            ActrError::DeliveryUncertain { operation_id, .. } if operation_id == "submitted"
        ));

        // The pre-submit operation remains eligible to finish on a replacement
        // route and is still reclaimed by its normal RAII drop path.
        drop(awaiting);
        assert_eq!(correlation.len(), 0);
    }

    #[tokio::test]
    async fn complete_from_envelope_resolves_pending() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let pending = correlation.register("req-1", ());
        let envelope = RpcEnvelope {
            request_id: "req-1".to_string(),
            route_key: "echo".to_string(),
            payload: Some(Bytes::from_static(b"resp")),
            ..Default::default()
        };
        let outcome = correlation
            .complete_from_envelope(envelope, None, || {
                panic!("peer must not be computed on the completed path")
            })
            .await;
        assert_eq!(outcome, CompleteOutcome::Completed);
        let result = pending.recv().await;
        assert_eq!(result.unwrap(), Bytes::from_static(b"resp"));
    }

    #[tokio::test]
    async fn peer_response_must_match_the_registered_actr() {
        let correlation = RpcCorrelation::<ActrId>::new();
        let target = ActrId {
            serial_number: 1,
            realm: "test@example.com".into(),
        };
        let other = ActrId {
            serial_number: 2,
            ..target.clone()
        };
        let pending = correlation.register("req-1", target.clone());
        let envelope = RpcEnvelope {
            request_id: "req-1".into(),
            route_key: "echo".into(),
            payload: Some(Bytes::from_static(b"response")),
            ..Default::default()
        };
        for caller in [None, Some((&other, None))] {
            assert_eq!(
                correlation
                    .complete_from_envelope_with_context(envelope.clone(), caller, None, || {
                        "unexpected peer".into()
                    })
                    .await,
                CompleteOutcome::Orphan
            );
            assert_eq!(correlation.len(), 1);
        }
        let outcome = correlation
            .complete_from_envelope_with_context(envelope, Some((&target, None)), None, || {
                panic!("the expected peer completes the pending call")
            })
            .await;
        assert_eq!(outcome, CompleteOutcome::Completed);
        assert_eq!(
            pending.recv().await.unwrap(),
            Bytes::from_static(b"response")
        );
    }

    #[tokio::test]
    async fn complete_from_envelope_orphan_computes_peer() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let envelope = RpcEnvelope {
            request_id: "req-unknown".to_string(),
            route_key: "echo".to_string(),
            payload: Some(Bytes::from_static(b"resp")),
            ..Default::default()
        };
        let outcome = correlation
            .complete_from_envelope(envelope, None, || "peer-1".to_string())
            .await;
        assert_eq!(outcome, CompleteOutcome::Orphan);
    }

    struct RejectResponseGuard;

    #[async_trait::async_trait]
    impl crate::lifecycle::IncomingGuard for RejectResponseGuard {
        async fn check(
            &self,
            request: crate::lifecycle::IncomingDispatchRequest<'_>,
        ) -> Result<(), crate::lifecycle::IncomingGuardError> {
            assert_eq!(
                request.envelope.direction,
                Some(actr_protocol::Direction::Response as i32)
            );
            assert_eq!(
                request.metadata.get("actrium.request.proof"),
                Ok(Some("host-signed-proof"))
            );
            Err(crate::lifecycle::IncomingGuardError::new(
                crate::lifecycle::IncomingGuardErrorCode::Revoked,
                "session revoked before response delivery",
            ))
        }

        async fn authenticate_response(
            &self,
            _response: &mut RpcEnvelope,
        ) -> Result<(), crate::lifecycle::IncomingGuardError> {
            Ok(())
        }

        async fn check_stream(
            &self,
            _request: crate::lifecycle::IncomingStreamChunk<'_>,
        ) -> Result<(), crate::lifecycle::IncomingGuardError> {
            unreachable!("response guard test does not dispatch streams")
        }
    }

    #[tokio::test]
    async fn rejected_response_delivers_guard_error_not_payload() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        correlation.set_incoming_guard(Some(Arc::new(RejectResponseGuard)));
        let pending = correlation.register("req-revoked", ());
        let envelope = RpcEnvelope {
            request_id: "req-revoked".to_string(),
            route_key: "echo".to_string(),
            payload: Some(Bytes::from_static(b"must-not-be-delivered")),
            direction: Some(actr_protocol::Direction::Response as i32),
            metadata: vec![actr_protocol::MetadataEntry {
                key: "actrium.request.proof".to_string(),
                value: "host-signed-proof".to_string(),
            }],
            ..Default::default()
        };
        assert_eq!(
            correlation
                .complete_from_envelope(envelope, None, || "peer".to_string())
                .await,
            CompleteOutcome::Completed
        );
        let error = pending.recv().await.unwrap_err();
        assert!(matches!(error, ActrError::PermissionDenied(_)));
        assert!(error.to_string().contains("session revoked"));
    }

    #[cfg(feature = "test-utils")]
    #[tokio::test]
    async fn into_receiver_detaches_guard_and_keeps_entry() {
        let correlation: RpcCorrelation<()> = RpcCorrelation::new();
        let rx = correlation.register("req-1", ()).into_receiver();
        // Guard consumed, but the entry must stay until completed/swept.
        assert_eq!(correlation.len(), 1);
        assert_eq!(
            correlation.complete("req-1", Ok(Bytes::from_static(b"resp"))),
            CompleteOutcome::Completed
        );
        assert_eq!(rx.await.unwrap().unwrap(), Bytes::from_static(b"resp"));
        assert_eq!(correlation.len(), 0);
    }

    #[test]
    fn envelope_response_to_result_maps_all_cases() {
        // Success payload.
        let ok = envelope_response_to_result(Some(Bytes::from_static(b"ok")), None);
        assert_eq!(ok.unwrap(), Bytes::from_static(b"ok"));

        // Wire error code reconstructs the precise variant (10002 = TimedOut).
        let err = envelope_response_to_result(
            None,
            Some(ErrorResponse {
                code: 10002,
                message: "deadline".to_string(),
            }),
        )
        .unwrap_err();
        assert!(matches!(err, ActrError::TimedOut), "got {err:?}");

        // Both present and both absent are inconsistent envelopes.
        let err = envelope_response_to_result(
            Some(Bytes::from_static(b"x")),
            Some(ErrorResponse {
                code: 10001,
                message: "boom".to_string(),
            }),
        )
        .unwrap_err();
        assert!(matches!(err, ActrError::DecodeFailure(_)), "got {err:?}");
        let err = envelope_response_to_result(None, None).unwrap_err();
        assert!(matches!(err, ActrError::DecodeFailure(_)), "got {err:?}");
    }
}
