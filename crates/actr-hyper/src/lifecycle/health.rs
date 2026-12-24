//! Node reachability health reporting.
//!
//! Exposes a credential-free, event-driven health projection so embedding
//! hosts and managed runtime readiness probes can observe sustained loss of
//! reachability (such as an authentication-parked reconnect loop, a terminal
//! realm denial, an access credential that expired while disconnected, or a
//! disconnect exceeding the configured grace window) without leaking
//! credentials, tokens, URLs, or request bodies into diagnostics.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::lifecycle::credential_manager::{
    access_credential_deadline, is_access_credential_expired,
};
use crate::lifecycle::session_state::{SessionPhase, SessionState};
use crate::wire::webrtc::{SignalingClient, SignalingEvent};

/// Default grace window before an ordinary signaling disconnect flips
/// [`ReachabilityHealth`] to `Unhealthy`.
pub const DEFAULT_REACHABILITY_DISCONNECT_GRACE: Duration = Duration::from_secs(60);

/// Sustained network reachability health of a running Actr node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachabilityHealth {
    /// Signaling is connected, or within the transient disconnect grace window
    /// with a valid, non-denied credential and an unparked reconnect policy.
    Healthy,
    /// Reachability has been lost terminally, parked on a precondition, lost
    /// across credential expiry, or disconnected beyond the grace window.
    Unhealthy(ReachabilityUnhealthyReason),
}

impl ReachabilityHealth {
    /// Whether the node currently satisfies the reachability health contract.
    pub const fn is_healthy(self) -> bool {
        matches!(self, Self::Healthy)
    }

    /// The bounded diagnostic reason when [`Self::Unhealthy`].
    pub const fn reason(self) -> Option<ReachabilityUnhealthyReason> {
        match self {
            Self::Healthy => None,
            Self::Unhealthy(reason) => Some(reason),
        }
    }
}

/// Bounded, credential-free reason codes for [`ReachabilityHealth::Unhealthy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachabilityUnhealthyReason {
    /// Realm membership was terminally denied (HTTP 403).
    MembershipDenied,
    /// Signaling reconnect is parked on an authentication rejection.
    SignalingAuthRejected,
    /// Signaling reconnect is parked on a non-authentication precondition.
    SignalingRecoveryParked,
    /// The access credential expired while signaling is disconnected.
    CredentialExpiredWhileDisconnected,
    /// Signaling remained disconnected beyond the configured grace window.
    SignalingDisconnectedBeyondGrace,
}

impl ReachabilityUnhealthyReason {
    /// Stable, credential-free diagnostic identifier suitable for logs and
    /// health status endpoints.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MembershipDenied => "membership_denied",
            Self::SignalingAuthRejected => "signaling_auth_rejected",
            Self::SignalingRecoveryParked => "signaling_recovery_parked",
            Self::CredentialExpiredWhileDisconnected => "credential_expired_while_disconnected",
            Self::SignalingDisconnectedBeyondGrace => "signaling_disconnected_beyond_grace",
        }
    }
}

impl fmt::Display for ReachabilityUnhealthyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Crate-internal projection of whether the recovery supervisor has parked
/// signaling reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignalingParkProjection {
    Unparked,
    AuthRejected,
    OtherPrecondition,
}

async fn evaluate_reachability_health(
    signaling_client: &Arc<dyn SignalingClient>,
    session_state: &SessionState,
    park: SignalingParkProjection,
    disconnected_since: &mut Option<Instant>,
    disconnect_grace: Duration,
) -> (ReachabilityHealth, Option<Instant>) {
    if session_state.phase().await == SessionPhase::RealmUnavailable {
        return (
            ReachabilityHealth::Unhealthy(ReachabilityUnhealthyReason::MembershipDenied),
            None,
        );
    }

    if signaling_client.is_connected() {
        *disconnected_since = None;
        return (ReachabilityHealth::Healthy, None);
    }

    let now_instant = Instant::now();
    let since = *disconnected_since.get_or_insert(now_instant);

    match park {
        SignalingParkProjection::AuthRejected => {
            return (
                ReachabilityHealth::Unhealthy(ReachabilityUnhealthyReason::SignalingAuthRejected),
                None,
            );
        }
        SignalingParkProjection::OtherPrecondition => {
            return (
                ReachabilityHealth::Unhealthy(ReachabilityUnhealthyReason::SignalingRecoveryParked),
                None,
            );
        }
        SignalingParkProjection::Unparked => {}
    }

    let snapshot = session_state.snapshot().await;
    let now_sys = SystemTime::now();
    if is_access_credential_expired(&snapshot, now_sys) {
        return (
            ReachabilityHealth::Unhealthy(
                ReachabilityUnhealthyReason::CredentialExpiredWhileDisconnected,
            ),
            None,
        );
    }

    let grace_deadline = since + disconnect_grace;
    if now_instant >= grace_deadline {
        return (
            ReachabilityHealth::Unhealthy(
                ReachabilityUnhealthyReason::SignalingDisconnectedBeyondGrace,
            ),
            None,
        );
    }

    let mut earliest = grace_deadline;
    if let Some(cred_deadline) = access_credential_deadline(&snapshot)
        && let Ok(remaining) = cred_deadline.duration_since(now_sys)
    {
        let cred_instant = now_instant + remaining;
        if cred_instant < earliest {
            earliest = cred_instant;
        }
    }
    (ReachabilityHealth::Healthy, Some(earliest))
}

/// Seed and spawn the background reachability health projection task.
pub(crate) async fn spawn_reachability_health_monitor(
    signaling_client: Arc<dyn SignalingClient>,
    session_state: SessionState,
    mut park_rx: watch::Receiver<SignalingParkProjection>,
    disconnect_grace: Duration,
    shutdown: CancellationToken,
) -> (watch::Receiver<ReachabilityHealth>, JoinHandle<()>) {
    let mut sig_events = signaling_client.subscribe_events();
    let mut sig_events_open = true;
    let mut readiness = session_state.subscribe_readiness();
    let mut credentials = session_state.subscribe_credentials();

    let mut disconnected_since = (!signaling_client.is_connected()).then(Instant::now);
    let initial_park = *park_rx.borrow_and_update();
    let (initial_health, _) = evaluate_reachability_health(
        &signaling_client,
        &session_state,
        initial_park,
        &mut disconnected_since,
        disconnect_grace,
    )
    .await;

    let (health_tx, health_rx) = watch::channel(initial_health);

    let handle = tokio::spawn(async move {
        loop {
            readiness.borrow_and_update();
            credentials.borrow_and_update();
            let park = *park_rx.borrow_and_update();

            let (next_health, next_deadline) = evaluate_reachability_health(
                &signaling_client,
                &session_state,
                park,
                &mut disconnected_since,
                disconnect_grace,
            )
            .await;

            health_tx.send_if_modified(|current| {
                if *current == next_health {
                    false
                } else {
                    match next_health {
                        ReachabilityHealth::Healthy => {
                            tracing::info!("reachability_health.recovered");
                        }
                        ReachabilityHealth::Unhealthy(reason) => {
                            tracing::warn!(
                                reason = reason.as_str(),
                                "reachability_health.unhealthy"
                            );
                        }
                    }
                    *current = next_health;
                    true
                }
            });

            let deadline_sleep = async {
                match next_deadline {
                    Some(deadline) => {
                        crate::timer::sleep_until(
                            crate::timer::ids::REACHABILITY_HEALTH_DEADLINE,
                            deadline,
                        )
                        .await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                event = sig_events.recv(), if sig_events_open => {
                    match event {
                        Ok(SignalingEvent::Connected) => {
                            disconnected_since = None;
                        }
                        Ok(SignalingEvent::Disconnected { .. }) => {
                            disconnected_since.get_or_insert_with(Instant::now);
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            sig_events_open = false;
                        }
                    }
                }
                changed = readiness.changed() => if changed.is_err() { break; },
                changed = credentials.changed() => if changed.is_err() { break; },
                changed = park_rx.changed() => if changed.is_err() { break; },
                _ = deadline_sleep => {}
            }
        }
    });

    (health_rx, handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::CredentialState;
    use crate::lifecycle::session_state::SessionSnapshot;
    use crate::transport::NetworkResult;
    use crate::wire::webrtc::{DisconnectReason, SignalingStats};
    use actr_protocol::prost::Message as _;
    use actr_protocol::{
        AIdCredential, ActrId, ActrType, IdentityClaims, Pong, RegisterRequest, RegisterResponse,
        RouteCandidatesRequest, RouteCandidatesResponse, ServiceAvailabilityState,
        SignalingEnvelope, TurnCredential, UnregisterResponse,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::UNIX_EPOCH;

    struct TestHealthSignalingClient {
        connected: AtomicBool,
        events_tx: broadcast::Sender<SignalingEvent>,
    }

    impl TestHealthSignalingClient {
        fn new(connected: bool) -> Arc<Self> {
            let (events_tx, _) = broadcast::channel(16);
            Arc::new(Self {
                connected: AtomicBool::new(connected),
                events_tx,
            })
        }

        fn set_connected(&self, connected: bool) {
            self.connected.store(connected, Ordering::Release);
            let event = if connected {
                SignalingEvent::Connected
            } else {
                SignalingEvent::Disconnected {
                    reason: DisconnectReason::StreamEnded,
                }
            };
            let _ = self.events_tx.send(event);
        }
    }

    #[async_trait::async_trait]
    impl SignalingClient for TestHealthSignalingClient {
        async fn connect(&self) -> NetworkResult<()> {
            Ok(())
        }
        async fn disconnect(&self) -> NetworkResult<()> {
            Ok(())
        }
        async fn send_register_request(
            &self,
            _request: RegisterRequest,
        ) -> NetworkResult<RegisterResponse> {
            unimplemented!()
        }
        async fn send_unregister_request(
            &self,
            _actr_id: ActrId,
            _credential: AIdCredential,
            _reason: Option<String>,
        ) -> NetworkResult<UnregisterResponse> {
            unimplemented!()
        }
        async fn send_heartbeat(
            &self,
            _actr_id: ActrId,
            _credential: AIdCredential,
            _availability: ServiceAvailabilityState,
            _power_reserve: f32,
            _mailbox_backlog: f32,
        ) -> NetworkResult<Pong> {
            unimplemented!()
        }
        async fn send_route_candidates_request(
            &self,
            _actr_id: ActrId,
            _credential: AIdCredential,
            _request: RouteCandidatesRequest,
        ) -> NetworkResult<RouteCandidatesResponse> {
            unimplemented!()
        }
        async fn get_signing_key(
            &self,
            _actr_id: ActrId,
            _credential: AIdCredential,
            _key_id: u32,
        ) -> NetworkResult<(u32, Vec<u8>)> {
            unimplemented!()
        }
        async fn send_envelope(&self, _envelope: SignalingEnvelope) -> NetworkResult<()> {
            Ok(())
        }
        async fn receive_envelope(&self) -> NetworkResult<Option<SignalingEnvelope>> {
            Ok(None)
        }
        fn is_connected(&self) -> bool {
            self.connected.load(Ordering::Acquire)
        }
        fn get_stats(&self) -> SignalingStats {
            SignalingStats::default()
        }
        fn subscribe_events(&self) -> broadcast::Receiver<SignalingEvent> {
            self.events_tx.subscribe()
        }
        async fn set_actr_id(&self, _actr_id: ActrId) {}
        async fn set_credential_state(&self, _credential_state: CredentialState) {}
        async fn clear_identity(&self) {}
    }

    fn make_session(ttl_secs: i64) -> SessionState {
        let actr_id = ActrId {
            realm: "test7@example.com".into(),
            serial_number: 1,
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let expires = (now + ttl_secs).max(1);
        let claims = IdentityClaims {
            realm: actr_id.realm.clone(),
            actr_id: actr_id.to_string_repr(),
            expires_at: expires as u64,
            protocol_version: 1,
            issuer: actr_id.realm.clone(),
            provider: "provider.example".into(),
            audience: "actr.signaling".into(),
            actr_type: ActrType {
                publisher: "acme".into(),
                name: "svc".into(),
                version: "1.0.0".into(),
            },
            member: "member-1".into(),
            client_key: "client-1".into(),
            role: actr_protocol::MemberRole::Owner as i32,
            development: None,
            actr_public_key: None,
        };
        SessionState::new(SessionSnapshot {
            actr_id,
            credential: AIdCredential {
                key_id: 1,
                claims: claims.encode_to_vec().into(),
                signature: bytes::Bytes::from_static(b"super-secret-signature-material"),
            },
            credential_expires_at: prost_types::Timestamp {
                seconds: expires,
                nanos: 0,
            },
            turn_credential: TurnCredential::default(),
            renewal_token: bytes::Bytes::from_static(b"super-secret-renewal-token-value"),
            renewal_token_expires_at: prost_types::Timestamp {
                seconds: expires + 3600,
                nanos: 0,
            },
            generation: 1,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_grace_and_recovery_transitions_health_deterministically() {
        let client = TestHealthSignalingClient::new(true);
        let session = make_session(3600);
        let (_park_tx, park_rx) = watch::channel(SignalingParkProjection::Unparked);
        let shutdown = CancellationToken::new();

        let (mut health_rx, handle) = spawn_reachability_health_monitor(
            client.clone() as Arc<dyn SignalingClient>,
            session,
            park_rx,
            Duration::from_secs(60),
            shutdown.clone(),
        )
        .await;

        assert_eq!(*health_rx.borrow(), ReachabilityHealth::Healthy);

        client.set_connected(false);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            *health_rx.borrow(),
            ReachabilityHealth::Healthy,
            "transient disconnect within grace must stay Healthy"
        );

        tokio::time::advance(Duration::from_secs(2)).await;
        health_rx
            .wait_for(|h| {
                *h == ReachabilityHealth::Unhealthy(
                    ReachabilityUnhealthyReason::SignalingDisconnectedBeyondGrace,
                )
            })
            .await
            .unwrap();

        client.set_connected(true);
        health_rx
            .wait_for(|h| *h == ReachabilityHealth::Healthy)
            .await
            .unwrap();

        shutdown.cancel();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn auth_park_expired_credential_and_realm_denial_flip_immediately_without_secret_leaks() {
        let client = TestHealthSignalingClient::new(false);
        let expired_session = make_session(-10);
        let (park_tx, park_rx) = watch::channel(SignalingParkProjection::Unparked);
        let shutdown = CancellationToken::new();

        let (mut health_rx, handle) = spawn_reachability_health_monitor(
            client.clone() as Arc<dyn SignalingClient>,
            expired_session.clone(),
            park_rx,
            Duration::from_secs(60),
            shutdown.clone(),
        )
        .await;

        assert_eq!(
            *health_rx.borrow(),
            ReachabilityHealth::Unhealthy(
                ReachabilityUnhealthyReason::CredentialExpiredWhileDisconnected
            )
        );

        park_tx.send_replace(SignalingParkProjection::AuthRejected);
        health_rx
            .wait_for(|h| {
                *h == ReachabilityHealth::Unhealthy(
                    ReachabilityUnhealthyReason::SignalingAuthRejected,
                )
            })
            .await
            .unwrap();

        expired_session.set_realm_unavailable().await;
        health_rx
            .wait_for(|h| {
                *h == ReachabilityHealth::Unhealthy(ReachabilityUnhealthyReason::MembershipDenied)
            })
            .await
            .unwrap();

        for reason in [
            ReachabilityUnhealthyReason::MembershipDenied,
            ReachabilityUnhealthyReason::SignalingAuthRejected,
            ReachabilityUnhealthyReason::SignalingRecoveryParked,
            ReachabilityUnhealthyReason::CredentialExpiredWhileDisconnected,
            ReachabilityUnhealthyReason::SignalingDisconnectedBeyondGrace,
        ] {
            let rendered = format!("{reason} {reason:?}");
            assert!(!rendered.contains("super-secret"));
            assert!(!rendered.contains("renewal"));
            assert!(!rendered.contains("signature"));
        }

        shutdown.cancel();
        handle.await.unwrap();
    }
}
