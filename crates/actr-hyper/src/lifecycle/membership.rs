//! Membership authority — the single owner of the node credential.
//!
//! A signaling handshake can reject a credential before a heartbeat connection
//! exists. The membership controller gives that socket path an on-demand route
//! to the credential manager without turning heartbeat into a second socket
//! driver. Proactive requests use the same serialized publication path.
//!
//! The controller owns the credential publication channel. Each successful
//! credential change advances a publication revision, including soft renewals;
//! this revision is deliberately separate from the session generation used to
//! invalidate runtime contexts after a hard rebind.

use std::sync::Arc;

use actr_protocol::{AIdCredential, ActrId, TurnCredential};
use prost_types::Timestamp;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::transport::AuthVerdict;

use super::credential_manager::{CredentialManager, ReacquireOutcome};
use super::session_state::SessionPhase;

/// Credential material published to socket consumers.
#[derive(Clone, Debug)]
pub struct PublishedCredential {
    pub credential: AIdCredential,
    pub credential_expires_at: Option<Timestamp>,
    pub turn_credential: Option<TurnCredential>,
    pub actr_id: ActrId,
    /// Monotonic publication revision. It advances on every successful
    /// credential change and is never compared with session or reconnect
    /// generations.
    pub revision: u64,
}

/// Result of one on-demand membership request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MembershipResolution {
    /// This request published a fresh credential.
    Published,
    /// A prior request already advanced beyond the reported revision.
    Superseded,
    /// Issuer was temporarily unavailable. The supervisor applies its normal
    /// reconnect backoff; a later auth rejection is a new on-demand trigger.
    Deferred,
    /// Rate limited by Issuer; caller should wait at least the returned delay
    /// outside `MembershipController` before retrying proactively.
    DeferredAfter(std::time::Duration),
    /// The realm denied membership. No automatic re-probe is scheduled.
    Denied,
    /// The controller shut down before resolving the request.
    Shutdown,
}

struct MembershipReport {
    verdict: AuthVerdict,
    stale_revision: u64,
    proactive: bool,
    resolution_tx: Option<oneshot::Sender<MembershipResolution>>,
}

impl MembershipReport {
    fn untracked(verdict: AuthVerdict, stale_revision: u64) -> Self {
        Self {
            verdict,
            stale_revision,
            proactive: false,
            resolution_tx: None,
        }
    }

    fn tracked(
        verdict: AuthVerdict,
        stale_revision: u64,
    ) -> (Self, oneshot::Receiver<MembershipResolution>) {
        let (resolution_tx, resolution_rx) = oneshot::channel();
        (
            Self {
                verdict,
                stale_revision,
                proactive: false,
                resolution_tx: Some(resolution_tx),
            },
            resolution_rx,
        )
    }

    fn finish(mut self, resolution: MembershipResolution) {
        if let Some(tx) = self.resolution_tx.take() {
            let _ = tx.send(resolution);
        }
    }
}

/// Cheap, clonable handle used by signaling and heartbeat reporters.
#[derive(Clone)]
pub struct MembershipHandle {
    credential_rx: watch::Receiver<Arc<PublishedCredential>>,
    report_tx: mpsc::Sender<MembershipReport>,
}

impl MembershipHandle {
    pub fn credential_rx(&self) -> watch::Receiver<Arc<PublishedCredential>> {
        self.credential_rx.clone()
    }

    pub fn current_revision(&self) -> u64 {
        self.credential_rx.borrow().revision
    }

    /// Submit an on-demand trigger without waiting for its outcome. Heartbeat
    /// uses this path because it never drives or parks the socket.
    pub async fn report(&self, verdict: AuthVerdict, stale_revision: u64) {
        if let Err(error) = self
            .report_tx
            .send(MembershipReport::untracked(verdict, stale_revision))
            .await
        {
            tracing::debug!(%error, "membership report dropped: controller gone");
        }
    }

    /// Submit an on-demand trigger and wait until the controller has either
    /// published, deferred, denied, or shut down. Signaling uses the result to
    /// avoid parking forever after a transient Issuer failure.
    pub(crate) async fn resolve(
        &self,
        verdict: AuthVerdict,
        stale_revision: u64,
    ) -> MembershipResolution {
        let (report, resolution_rx) = MembershipReport::tracked(verdict, stale_revision);
        if self.report_tx.send(report).await.is_err() {
            return MembershipResolution::Shutdown;
        }
        resolution_rx
            .await
            .unwrap_or(MembershipResolution::Shutdown)
    }

    pub(crate) async fn resolve_proactive(&self) -> MembershipResolution {
        let (mut report, resolution_rx) =
            MembershipReport::tracked(AuthVerdict::Rejected, self.current_revision());
        report.proactive = true;
        if self.report_tx.send(report).await.is_err() {
            return MembershipResolution::Shutdown;
        }
        resolution_rx
            .await
            .unwrap_or(MembershipResolution::Shutdown)
    }
}

/// Owns the credential and serializes on-demand re-acquire requests.
pub struct MembershipController {
    engine: CredentialManager,
    credential_tx: watch::Sender<Arc<PublishedCredential>>,
    credential_changes: watch::Receiver<()>,
    report_rx: mpsc::Receiver<MembershipReport>,
    /// Publish happens-before this supervisor fact, carrying the exact
    /// credential revision that became visible to socket consumers.
    wake_socket: Arc<dyn Fn(u64) + Send + Sync>,
    shutdown: CancellationToken,
}

impl MembershipController {
    pub fn new(
        engine: CredentialManager,
        seed: PublishedCredential,
        wake_socket: Arc<dyn Fn(u64) + Send + Sync>,
        shutdown: CancellationToken,
    ) -> (Self, MembershipHandle) {
        let (credential_tx, credential_rx) = watch::channel(Arc::new(seed));
        let (report_tx, report_rx) = mpsc::channel(64);
        let credential_changes = engine.session_state().subscribe_credentials();
        (
            Self {
                engine,
                credential_tx,
                credential_changes,
                report_rx,
                wake_socket,
                shutdown,
            },
            MembershipHandle {
                credential_rx,
                report_tx,
            },
        )
    }

    fn current_revision(&self) -> u64 {
        self.credential_tx.borrow().revision
    }

    /// Stamp the next publication revision, publish the material, then submit
    /// the material fact to the sole recovery-policy owner. The credential
    /// manager's session generation is not used as the publication clock.
    fn publish_then_wake(&self, mut published: PublishedCredential) {
        published.revision = self
            .current_revision()
            .checked_add(1)
            .expect("credential publication revision exhausted");
        let revision = published.revision;
        self.credential_tx.send_replace(Arc::new(published));
        (self.wake_socket)(revision);
        tracing::info!(revision, "membership: published credential recovery fact");
    }

    pub async fn run(mut self) {
        tracing::info!("membership controller loop started");
        let mut credentials = self.credential_changes.clone();
        let mut deferred_next: Option<MembershipReport> = None;
        loop {
            let report = if let Some(next) = deferred_next.take() {
                next
            } else {
                tokio::select! {
                    biased;
                    _ = self.shutdown.cancelled() => {
                        tracing::info!("membership controller loop shutting down");
                        return;
                    }
                    changed = credentials.changed() => {
                        if changed.is_err() { return; }
                        let published = self.engine.published_credential().await;
                        let current = self.credential_tx.borrow().clone();
                        if published.actr_id != current.actr_id
                            || published.credential != current.credential
                            || published.credential_expires_at != current.credential_expires_at
                            || published.turn_credential != current.turn_credential
                        {
                            self.publish_then_wake(published);
                        }
                        continue;
                    }
                    report = self.report_rx.recv() => match report {
                        Some(report) => report,
                        None => return,
                    }
                }
            };

            let current = self.current_revision();
            if !matches!(report.verdict, AuthVerdict::RealmDenied)
                && report.stale_revision < current
            {
                tracing::debug!(
                    stale_revision = report.stale_revision,
                    current_revision = current,
                    "membership: request already handled"
                );
                report.finish(MembershipResolution::Superseded);
                continue;
            }

            let was_proactive = report.proactive;
            let resolution = if was_proactive {
                self.handle_proactive().await
            } else {
                match report.verdict {
                    AuthVerdict::RealmDenied => {
                        self.mark_denied().await;
                        MembershipResolution::Denied
                    }
                    AuthVerdict::Rejected => self.handle_rejection(report.stale_revision).await,
                }
            };

            // Coalesce reports that arrived concurrently while the single-flight
            // Issuer round-trip was in progress so simultaneous heartbeat,
            // signaling, and relay rejections do not fan out back-to-back calls.
            let post_revision = self.current_revision();
            while let Ok(queued) = self.report_rx.try_recv() {
                if !queued.proactive && matches!(queued.verdict, AuthVerdict::RealmDenied) {
                    self.mark_denied().await;
                    queued.finish(MembershipResolution::Denied);
                    continue;
                }
                if queued.stale_revision < post_revision {
                    queued.finish(MembershipResolution::Superseded);
                    continue;
                }
                if resolution != MembershipResolution::Published
                    && (!was_proactive || queued.proactive)
                {
                    queued.finish(resolution);
                } else {
                    // Either `resolution == Published` and `queued` already
                    // targets the newly published `post_revision` (so that
                    // fresh revision itself was rejected and needs its own
                    // recovery round), or a non-proactive `Rejected` arrived
                    // during a failed proactive soft-renew (so `/reissue`
                    // fallback must run immediately on the next iteration).
                    deferred_next = Some(queued);
                    break;
                }
            }

            report.finish(resolution);
        }
    }

    async fn handle_proactive(&self) -> MembershipResolution {
        if self.engine.phase().await == SessionPhase::RealmUnavailable {
            return MembershipResolution::Denied;
        }
        let outcome = tokio::select! {
            _ = self.shutdown.cancelled() => return MembershipResolution::Shutdown,
            outcome = self.engine.proactive_renewal() => outcome,
        };
        match outcome {
            ReacquireOutcome::Renewed(published) => {
                self.publish_then_wake(published);
                MembershipResolution::Published
            }
            ReacquireOutcome::Denied => {
                self.mark_denied().await;
                MembershipResolution::Denied
            }
            ReacquireOutcome::Deferred(reason) => {
                tracing::warn!(%reason, "membership: proactive renewal deferred");
                MembershipResolution::Deferred
            }
            ReacquireOutcome::RateLimited {
                reason,
                retry_after,
            } => {
                tracing::warn!(%reason, ?retry_after, "membership: proactive renewal rate limited");
                retry_after.map_or(
                    MembershipResolution::Deferred,
                    MembershipResolution::DeferredAfter,
                )
            }
        }
    }

    async fn handle_rejection(&mut self, stale_revision: u64) -> MembershipResolution {
        if self.engine.phase().await == SessionPhase::RealmUnavailable {
            return MembershipResolution::Denied;
        }

        tracing::warn!(
            stale_revision,
            "membership: credential rejected; running one on-demand re-acquire"
        );
        match self.engine.reacquire().await {
            ReacquireOutcome::Renewed(published) => {
                self.publish_then_wake(published);
                MembershipResolution::Published
            }
            ReacquireOutcome::Denied => {
                self.mark_denied().await;
                MembershipResolution::Denied
            }
            ReacquireOutcome::Deferred(reason) => {
                tracing::warn!(
                    %reason,
                    "membership: on-demand re-acquire deferred; awaiting another external trigger"
                );
                MembershipResolution::Deferred
            }
            ReacquireOutcome::RateLimited {
                reason,
                retry_after,
            } => {
                tracing::warn!(
                    %reason,
                    ?retry_after,
                    "membership: on-demand re-acquire rate limited; awaiting another external trigger"
                );
                retry_after.map_or(
                    MembershipResolution::Deferred,
                    MembershipResolution::DeferredAfter,
                )
            }
        }
    }

    async fn mark_denied(&self) {
        self.engine.mark_realm_unavailable().await;
        tracing::error!(
            error_category = "membership_denied",
            severity = 10,
            "membership: realm denied; automatic recovery is stopped"
        );
    }
}

/// Spawn the credential publication coordinator.
pub fn spawn_membership_controller(
    controller: MembershipController,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(controller.run())
}

#[cfg(test)]
#[path = "membership_tests.rs"]
mod tests;
