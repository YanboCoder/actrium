//! Audited production-timer facade for RFC-0400.
//!
//! Every timer created by `actr-hyper` production code is assigned one stable
//! ID and one normative category in [`ids::ALL`]. Test-only code may continue
//! to use Tokio's clock directly. Timers owned by dependencies are registered
//! through [`register_external`] at the configuration boundary.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior};

/// RFC-0400 timer categories. Adding a category requires an RFC amendment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)] // Keep the complete normative RFC category set.
pub(crate) enum TimerCategory {
    BusinessHysteresis,
    ProtocolSelection,
    ProtocolSchedule,
    RetentionExpiry,
    FailureDeadline,
    FailureBackoff,
    CompatibilityPolling,
    CompatibilityDebounce,
}

impl TimerCategory {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::BusinessHysteresis => "business_hysteresis",
            Self::ProtocolSelection => "protocol_selection",
            Self::ProtocolSchedule => "protocol_schedule",
            Self::RetentionExpiry => "retention_expiry",
            Self::FailureDeadline => "failure_deadline",
            Self::FailureBackoff => "failure_backoff",
            Self::CompatibilityPolling => "compatibility_polling",
            Self::CompatibilityDebounce => "compatibility_debounce",
        }
    }
}

/// One source-controlled inventory row.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // Inventory metadata is consumed by the drift test and tooling.
pub(crate) struct TimerDefinition {
    pub(crate) symbol: &'static str,
    pub(crate) id: &'static str,
    pub(crate) owner: &'static str,
    pub(crate) category: TimerCategory,
    pub(crate) duration_source: &'static str,
    pub(crate) arm_condition: &'static str,
    pub(crate) success_signal: &'static str,
    pub(crate) interrupt_source: &'static str,
    pub(crate) expiry_effect: &'static str,
    pub(crate) reset_rule: &'static str,
    pub(crate) external: bool,
}

macro_rules! timer_inventory {
    (
        $(
            $(#[$entry_attr:meta])*
            $symbol:ident => {
                id: $id:literal,
                owner: $owner:literal,
                category: $category:ident,
                duration: $duration:literal,
                arm: $arm:literal,
                success: $success:literal,
                interrupt: $interrupt:literal,
                expiry: $expiry:literal,
                reset: $reset:literal,
                external: $external:literal
            }
        ),+ $(,)?
    ) => {
        pub(crate) mod ids {
            use super::{TimerCategory, TimerDefinition};
            $(
                $(#[$entry_attr])*
                #[allow(dead_code)] // Some entries are feature-gated in production.
                pub(crate) const $symbol: TimerDefinition = TimerDefinition {
                    symbol: stringify!($symbol),
                    id: $id,
                    owner: $owner,
                    category: TimerCategory::$category,
                    duration_source: $duration,
                    arm_condition: $arm,
                    success_signal: $success,
                    interrupt_source: $interrupt,
                    expiry_effect: $expiry,
                    reset_rule: $reset,
                    external: $external,
                };
            )+

            #[allow(dead_code)] // Read by audit tests and external inventory tooling.
            pub(crate) const ALL: &[TimerDefinition] =
                &[$($(#[$entry_attr])* $symbol),+];
        }
    };
}

timer_inventory! {
    OCI_IMAGE_UNPACK => {
        id: "oci.image.unpack", owner: "oci_image", category: FailureDeadline,
        duration: "1h", arm: "start the isolated image extractor",
        success: "extractor exits", interrupt: "attach cancellation",
        expiry: "drop the extractor process", reset: "next operation only", external: false
    },
    OCI_RUNTIME_VERSION => {
        id: "oci.runtime.version", owner: "oci_runtime", category: FailureDeadline,
        duration: "5s", arm: "probe the configured runtime",
        success: "version command exits", interrupt: "host validation cancellation",
        expiry: "drop the probe process", reset: "next operation only", external: false
    },
    OCI_EXIT_REPORT => {
        id: "oci.runtime.exit_report", owner: "oci_runtime", category: FailureDeadline,
        duration: "EXIT_REPORT_GRACE", arm: "the Guest IPC disconnects",
        success: "supervisor reports the Guest exit", interrupt: "supervisor pipe closes",
        expiry: "classify the Guest as disconnected", reset: "next operation only", external: false
    },
    OCI_CONTAINER_START => {
        id: "oci.runtime.container_start", owner: "oci_runtime", category: FailureDeadline,
        duration: "START_TIMEOUT", arm: "start the supervisor and wait for the Guest socket",
        success: "authenticated Guest connects", interrupt: "startup cancellation or Guest exit",
        expiry: "stop the partial container", reset: "next operation only", external: false
    },
    OCI_CONTAINER_STOP => {
        id: "oci.runtime.container_stop", owner: "oci_runtime", category: FailureDeadline,
        duration: "15s", arm: "close the supervisor control pipe",
        success: "supervisor exits", interrupt: "teardown cancellation",
        expiry: "leave cleanup pending for reconciliation", reset: "next operation only", external: false
    },
    OCI_WORKLOAD_START => {
        id: "oci.workload.start", owner: "oci_workload", category: FailureDeadline,
        duration: "absolute START_TIMEOUT", arm: "start the container and IPC session",
        success: "Guest handshake completes", interrupt: "startup cancellation",
        expiry: "fail startup", reset: "next operation only", external: false
    },
    OCI_WORKLOAD_INVOKE => {
        id: "oci.workload.invoke", owner: "oci_workload", category: FailureDeadline,
        duration: "host execution deadline", arm: "send an OCI invocation",
        success: "matching invocation result", interrupt: "IPC failure or host shutdown",
        expiry: "fail the invocation and stop an unsettled session", reset: "next operation only", external: false
    },
    OCI_IPC_WRITE => {
        id: "oci.ipc.write", owner: "oci_workload", category: FailureDeadline,
        duration: "IPC_WRITE_TIMEOUT", arm: "write an enqueued OCI IPC frame",
        success: "frame is written", interrupt: "session failure or teardown",
        expiry: "fail the OCI IPC session", reset: "next frame only", external: false
    },
    OCI_STREAM_CALLBACK => {
        id: "oci.stream.callback", owner: "oci_streams", category: FailureDeadline,
        duration: "CALLBACK_TIMEOUT", arm: "enqueue a DataStream chunk for the Guest",
        success: "matching callback result", interrupt: "session failure or teardown",
        expiry: "fail the OCI IPC session", reset: "next delivery only", external: false
    },
    OCI_HTTPS_STREAM_ACTIVATION => {
        id: "oci.https.stream_activation", owner: "oci_https_stream", category: FailureDeadline,
        duration: "minimum of ACTIVATION_TIMEOUT and the egress grant expiry",
        arm: "reserve an OCI HTTPS stream handle", success: "first valid read of the handle",
        interrupt: "handle closed, Actr exit or grant revocation",
        expiry: "release the unused handle without sending the request", reset: "next stream only", external: false
    },
    OCI_HTTPS_STREAM_LIFETIME => {
        id: "oci.https.stream_lifetime", owner: "oci_https_stream", category: FailureDeadline,
        duration: "minimum of STREAM_LIFETIME and the egress grant expiry",
        arm: "first valid read of an OCI HTTPS stream", success: "caller closes the handle",
        interrupt: "caller cancellation, Actr exit or grant revocation",
        expiry: "abort the response and discard buffered bytes", reset: "next stream only", external: false
    },
    OCI_HTTPS_STREAM_OUTCOME_RETENTION => {
        id: "oci.https.stream_outcome_retention", owner: "oci_https_stream", category: RetentionExpiry,
        duration: "OUTCOME_RETENTION", arm: "retain a terminal error after grant loss",
        success: "caller closes the handle", interrupt: "Guest session closes",
        expiry: "remove the retained result", reset: "next stream only", external: false
    },
    OCI_HTTPS_STREAM_HEADERS => {
        id: "oci.https.stream_headers", owner: "oci_https_stream", category: FailureDeadline,
        duration: "CONNECT_TIMEOUT", arm: "resolve and send the authorized HTTPS request",
        success: "upstream response headers arrive", interrupt: "stream cancellation or expiry",
        expiry: "discard the request and surface the timeout", reset: "next stream only", external: false
    },
    OCI_HTTPS_STREAM_UPSTREAM_IDLE => {
        id: "oci.https.stream_upstream_idle", owner: "oci_https_stream", category: FailureDeadline,
        duration: "IDLE_TIMEOUT", arm: "wait for the next response chunk",
        success: "chunk or EOF arrives", interrupt: "stream cancellation or expiry",
        expiry: "close the idle upstream response", reset: "next upstream read", external: false
    },
    OCI_HTTPS_STREAM_CONSUMER_IDLE => {
        id: "oci.https.stream_consumer_idle", owner: "oci_https_stream", category: FailureDeadline,
        duration: "IDLE_TIMEOUT", arm: "queue response bytes for the Guest",
        success: "bounded queue accepts the chunk", interrupt: "stream cancellation or expiry",
        expiry: "close the upstream response when the Guest stops consuming",
        reset: "next queued chunk", external: false
    },
    OCI_CALLER_SCOPE => {
        id: "oci.workload.caller_scope", owner: "oci_workload", category: FailureDeadline,
        duration: "invocation request scope deadline", arm: "send an OCI invocation",
        success: "matching invocation result", interrupt: "parent scope cancellation",
        expiry: "cancel scoped host operations while IPC settles", reset: "next invocation", external: false
    },
    OCI_WORKLOAD_SHUTDOWN_ACK => {
        id: "oci.workload.shutdown_ack", owner: "oci_workload", category: FailureDeadline,
        duration: "remaining hook deadline", arm: "send the Guest shutdown frame",
        success: "matching shutdown acknowledgement", interrupt: "Guest exit or teardown cancellation",
        expiry: "return a shutdown timeout", reset: "next operation only", external: false
    },
    WASM_RECOVERY_REPLY_DRAIN => {
        id: "wasm.node.recovery_reply_drain", owner: "node", category: FailureDeadline,
        duration: "5s", arm: "replacement Guest initialization fails and request intake closes",
        success: "queued replies and SCTP sends drain", interrupt: "node shutdown",
        expiry: "finish node teardown", reset: "next operation only", external: false
    },
    OCI_REPLY_DRAIN => {
        id: "oci.node.reply_drain", owner: "node", category: FailureDeadline,
        duration: "5s", arm: "Guest fails and request intake closes",
        success: "queued replies and SCTP sends drain", interrupt: "node shutdown",
        expiry: "finish node teardown", reset: "next operation only", external: false
    },
    OCI_RTC_SEND_DRAIN_POLL => {
        id: "oci.rtc.send_drain_poll", owner: "rtc_manager", category: CompatibilityPolling,
        duration: "10ms", arm: "a closing node has outstanding reliable RPC bytes",
        success: "SCTP queue drains", interrupt: "lane cancellation or node drain deadline",
        expiry: "check outstanding bytes again", reset: "while reliable sends remain queued", external: false
    },
    ACTR_REF_TASK_SHUTDOWN => {
        id: "actr_ref.task_shutdown", owner: "actr_ref", category: FailureDeadline,
        duration: "recovery teardown deadline + fixed 5s margin", arm: "actr shutdown begins",
        success: "task JoinHandle completes",
        interrupt: "task completion", expiry: "abort unfinished task", reset: "never", external: false
    },
    EXECUTOR_DISPATCH => {
        id: "executor.dispatch", owner: "executor", category: FailureDeadline,
        duration: "DispatchConcurrency.dispatch_timeout", arm: "concurrent guest dispatch starts",
        success: "guarded dispatch future completes", interrupt: "runner shutdown or completion",
        expiry: "poison runner and return timeout", reset: "new dispatch only", external: false
    },
    DATA_CHUNK_REGISTRY_SHUTDOWN => {
        id: "inbound.data_chunk_registry.shutdown", owner: "data_chunk_registry", category: FailureDeadline,
        duration: "SHUTDOWN_JOIN_TIMEOUT", arm: "registry shutdown joins workers",
        success: "all workers join", interrupt: "worker completion", expiry: "abort remaining workers",
        reset: "never", external: false
    },
    REACHABILITY_HEALTH_DEADLINE => {
        id: "lifecycle.health.reachability_deadline", owner: "health", category: BusinessHysteresis,
        duration: "earlier of signaling disconnect grace or remaining access credential lifetime",
        arm: "signaling disconnects while credential is still valid and reconnect is unparked",
        success: "signaling reconnects", interrupt: "park state change, realm denial, or shutdown",
        expiry: "transition reachability health to Unhealthy", reset: "next disconnect edge", external: false
    },
    CREDENTIAL_PROACTIVE_RENEWAL => {
        id: "lifecycle.credential.proactive_renewal", owner: "credential_manager", category: ProtocolSchedule,
        duration: "lead time before the earlier credential or renewal token expiry",
        arm: "authenticated session installed", success: "fresh credential installed",
        interrupt: "session replacement or shutdown", expiry: "request renewal",
        reset: "recompute from the new credential pair", external: false
    },
    CREDENTIAL_PROACTIVE_ATTEMPT => {
        id: "lifecycle.credential.proactive_attempt", owner: "credential_manager", category: FailureDeadline,
        duration: "half the remaining credential/token lifetime, capped at 30s",
        arm: "proactive renewal request starts", success: "renewal completes",
        interrupt: "session replacement or shutdown", expiry: "cancel the late attempt",
        reset: "a new authorized attempt", external: false
    },
    CREDENTIAL_PROACTIVE_RETRY => {
        id: "lifecycle.credential.proactive_retry", owner: "credential_manager", category: FailureBackoff,
        duration: "retry backoff bounded by the earlier credential or token expiry",
        arm: "transient renewal failure", success: "fresh credential installed",
        interrupt: "session replacement or shutdown", expiry: "retry while authority remains valid",
        reset: "successful renewal", external: false
    },
    CREDENTIAL_RATE_LIMIT => {
        id: "lifecycle.credential.rate_limit", owner: "credential_manager", category: FailureBackoff,
        duration: "server Retry-After", arm: "credential renewal is rate limited",
        success: "retry-after deadline", interrupt: "renewal task cancellation",
        expiry: "return rate-limited result", reset: "new Retry-After response", external: false
    },
    CREDENTIAL_RETRY_BACKOFF => {
        id: "lifecycle.credential.retry_backoff", owner: "credential_manager", category: FailureBackoff,
        duration: "credential Backoff policy", arm: "retryable credential renewal failure",
        success: "backoff deadline", interrupt: "renewal task cancellation",
        expiry: "return retryable result", reset: "new renewal sequence", external: false
    },
    ISSUER_CONTROL_ATTEMPT_RETRY => {
        id: "issuer.control_attempt.retry", owner: "issuer_client", category: FailureBackoff,
        duration: "server Retry-After or bounded exponential backoff, capped by CONTROL_ATTEMPT_RETRY_DEADLINE", arm: "an idempotent Issuer request has an ambiguous transport result or an in-progress response",
        success: "retry delay expires", interrupt: "request cancellation",
        expiry: "resend the exact protobuf request body", reset: "each retry until the absolute attempt deadline", external: false
    },
    VERIFIER_EVIDENCE_RENEWAL => {
        id: "verifier.evidence.renewal", owner: "verifier", category: ProtocolSchedule,
        duration: "remaining assurance lifetime minus the renewal window",
        arm: "the Verifier signs the current state",
        success: "same state is signed again", interrupt: "node shutdown or session generation changes",
        expiry: "submit the current Actr state", reset: "new accepted conclusion", external: false
    },
    VERIFIER_EVIDENCE_RETRY => {
        id: "verifier.evidence.retry", owner: "verifier", category: FailureBackoff,
        duration: "2s", arm: "a state report fails",
        success: "the Verifier signs the current state", interrupt: "node shutdown or session generation changes",
        expiry: "retry the current Actr state", reset: "next unsuccessful attempt", external: false
    },
    EXTERNAL_VERIFIER_HTTP_REQUEST => {
        id: "verifier.http.request", owner: "verifier", category: FailureDeadline,
        duration: "8s", arm: "an authenticated Verifier request is sent",
        success: "the response body completes", interrupt: "request cancellation",
        expiry: "report the Verifier as unavailable", reset: "next request only", external: true
    },
    HEARTBEAT_POWER_RESERVE => {
        id: "lifecycle.heartbeat.power_reserve", owner: "heartbeat", category: FailureDeadline,
        duration: "POWER_RESERVE_FETCH_TIMEOUT", arm: "heartbeat samples power reserve",
        success: "power reserve future completes", interrupt: "heartbeat task cancellation",
        expiry: "use conservative fallback", reset: "each heartbeat sample", external: false
    },
    HEARTBEAT_PONG => {
        id: "lifecycle.heartbeat.pong", owner: "heartbeat", category: FailureDeadline,
        duration: "40% heartbeat interval, minimum 1s", arm: "heartbeat ping is sent",
        success: "pong response", interrupt: "heartbeat task cancellation",
        expiry: "record heartbeat failure", reset: "next ping", external: false
    },
    HEARTBEAT_SCHEDULE => {
        id: "lifecycle.heartbeat.schedule", owner: "heartbeat", category: ProtocolSchedule,
        duration: "configured heartbeat_interval", arm: "heartbeat task starts",
        success: "next protocol tick", interrupt: "shutdown or actr-id update",
        expiry: "send heartbeat", reset: "configured interval only", external: false
    },
    ACTRIUM_SESSION_HEARTBEAT => {
        id: "actrium.front.session_heartbeat", owner: "actrium_front", category: ProtocolSchedule,
        duration: "Service-granted lease heartbeat_interval_ms", arm: "Actrium Front session attaches or resumes",
        success: "next protocol tick", interrupt: "detach, session expiry, or last session handle drop",
        expiry: "send session Heartbeat to renew the lease", reset: "Service-granted interval only", external: false
    },
    ACTRIUM_SESSION_CHANNEL_RECOVERY => {
        id: "actrium.front.session_channel_recovery", owner: "actrium_front", category: FailureBackoff,
        duration: "CHANNEL_RECOVERY_POLL bounded by CHANNEL_RECOVERY_TIMEOUT", arm: "Resume waits for a verified channel after a reconnect",
        success: "a verified peer channel becomes available", interrupt: "request cancellation or the recovery deadline",
        expiry: "return the terminal channel error so the Host can Attach a fresh session", reset: "each Resume call", external: false
    },
    ACTRIUM_SESSION_LEASE_MIGRATION => {
        id: "actrium.front.session_lease_migration", owner: "actrium_front", category: FailureDeadline,
        duration: "LEASE_MIGRATION_LEAD_SECS before the lease deadline, then LEASE_MIGRATION_POLL",
        arm: "the lease approaches the earlier of its lease and credential expiry",
        success: "Resume moves the lease onto the authenticated replacement channel before the deadline",
        interrupt: "Detach, or a successful migration rescheduling the window",
        expiry: "the lease expires and the heartbeat's ChannelExpired path has to re-Attach", reset: "every Attach/Resume deadline change", external: false
    },
    RECOVERY_CLEANUP_TEARDOWN => {
        id: "lifecycle.recovery.cleanup_teardown", owner: "recovery_supervisor", category: FailureDeadline,
        duration: "remaining cleanup obligation deadline", arm: "cleanup effect starts",
        success: "cleanup reaches its local goal", interrupt: "effect cancellation or completion",
        expiry: "report abandoned teardown", reset: "new cleanup obligation only", external: false
    },
    RECOVERY_OFFLINE_TEARDOWN => {
        id: "lifecycle.recovery.offline_teardown", owner: "recovery_supervisor", category: FailureDeadline,
        duration: "remaining offline obligation deadline", arm: "confirmed-offline effect starts",
        success: "offline teardown reaches its local goal", interrupt: "path reversal or completion",
        expiry: "report abandoned teardown", reset: "new offline obligation only", external: false
    },
    RECOVERY_OFFLINE_CANDIDATE => {
        id: "lifecycle.recovery.offline_candidate", owner: "recovery_supervisor", category: BusinessHysteresis,
        duration: "observed_at + PolicyConfig.offline_grace", arm: "first accepted offline observation",
        success: "online or unknown path fact", interrupt: "candidate replacement, cleanup, or shutdown",
        expiry: "enqueue matching OfflineGraceExpired", reset: "new material offline transition only", external: false
    },
    RECOVERY_SHUTDOWN_OVERALL => {
        id: "lifecycle.recovery.shutdown_overall", owner: "recovery_supervisor", category: FailureDeadline,
        duration: "PolicyConfig.shutdown_deadline", arm: "app termination cleanup is requested",
        success: "supervisor shutdown completes", interrupt: "supervisor termination",
        expiry: "enqueue matching ShutdownDeadlineExpired", reset: "one terminating lifecycle only", external: false
    },
    RECOVERY_CLEANUP_OBLIGATION => {
        id: "lifecycle.recovery.cleanup_obligation", owner: "recovery_supervisor", category: FailureDeadline,
        duration: "absolute cleanup obligation deadline", arm: "cleanup work is created",
        success: "cleanup obligation is extinguished", interrupt: "matching completion or shutdown",
        expiry: "enqueue matching cleanup TeardownDeadlineExpired", reset: "new cleanup obligation only", external: false
    },
    RECOVERY_OFFLINE_OBLIGATION => {
        id: "lifecycle.recovery.offline_obligation", owner: "recovery_supervisor", category: FailureDeadline,
        duration: "absolute offline-disconnect obligation deadline", arm: "offline candidate commits",
        success: "offline obligation is extinguished", interrupt: "path reversal, completion, or shutdown",
        expiry: "enqueue matching offline TeardownDeadlineExpired", reset: "new offline obligation only", external: false
    },
    RECOVERY_BOOTSTRAP_PHASE => {
        id: "lifecycle.recovery.bootstrap_phase", owner: "recovery_supervisor", category: FailureDeadline,
        duration: "PolicyConfig.bootstrap_phase_deadline", arm: "gated supervisor starts without an authoritative phase",
        success: "foreground or background phase arrives", interrupt: "first authoritative phase or shutdown",
        expiry: "enqueue BootstrapPhaseDeadlineExpired", reset: "never", external: false
    },
    RECOVERY_RETRY_BACKOFF => {
        id: "lifecycle.recovery.retry_backoff", owner: "recovery_supervisor", category: FailureBackoff,
        duration: "absolute recovery retry deadline", arm: "recovery effect receives a Retry verdict",
        success: "matching retry deadline", interrupt: "material recovery trigger, pause, or shutdown",
        expiry: "enqueue matching recovery RetryDeadlineExpired", reset: "new classified recovery failure only", external: false
    },
    RECOVERY_CLEANUP_RETRY_BACKOFF => {
        id: "lifecycle.recovery.cleanup_retry_backoff", owner: "recovery_supervisor", category: FailureBackoff,
        duration: "absolute cleanup retry deadline", arm: "cleanup effect receives a Retry verdict",
        success: "matching retry deadline", interrupt: "material cleanup trigger or shutdown",
        expiry: "enqueue matching cleanup RetryDeadlineExpired", reset: "new classified cleanup failure only", external: false
    },
    RECOVERY_OFFLINE_RETRY_BACKOFF => {
        id: "lifecycle.recovery.offline_retry_backoff", owner: "recovery_supervisor", category: FailureBackoff,
        duration: "absolute offline-disconnect retry deadline", arm: "offline effect receives a Retry verdict",
        success: "matching retry deadline", interrupt: "path reversal, material trigger, or shutdown",
        expiry: "enqueue matching offline RetryDeadlineExpired", reset: "new classified offline failure only", external: false
    },
    NETWORK_EVENT_ACCEPTANCE => {
        id: "lifecycle.network_event.acceptance", owner: "network_event_handle", category: FailureDeadline,
        duration: "NetworkEventHandle.result_timeout", arm: "caller submits lifecycle fact",
        success: "supervisor acknowledges acceptance", interrupt: "response channel close",
        expiry: "return acceptance timeout without cancelling work", reset: "new submitted fact", external: false
    },
    EXTERNAL_ISSUER_HTTP_REQUEST => {
        id: "external.issuer.http_request", owner: "reqwest", category: FailureDeadline,
        duration: "fixed 30s client request timeout", arm: "Issuer HTTP client sends a request",
        success: "HTTP response future completes", interrupt: "request cancellation or client drop",
        expiry: "return reqwest timeout", reset: "new HTTP request only", external: true
    },
    NODE_RPC_RESPONSE => {
        id: "lifecycle.node.rpc_response", owner: "node", category: FailureDeadline,
        duration: "request envelope deadline", arm: "node awaits actr response",
        success: "response future completes", interrupt: "node shutdown or completion",
        expiry: "return unavailable timeout", reset: "new request only", external: false
    },
    NODE_UNREGISTER => {
        id: "lifecycle.node.unregister", owner: "node", category: FailureDeadline,
        duration: "fixed 5s", arm: "node unregisters during shutdown",
        success: "unregister response", interrupt: "shutdown completion",
        expiry: "continue bounded shutdown", reset: "never", external: false
    },
    MAILBOX_DEPTH_FALLBACK => {
        id: "lifecycle.mailbox.depth_fallback", owner: "node.mailbox", category: CompatibilityPolling,
        duration: "fixed 1s", arm: "third-party mailbox lacks depth observer",
        success: "mailbox status sample", interrupt: "shutdown or observer availability",
        expiry: "read mailbox depth", reset: "each compatibility sample", external: false
    },
    MAILBOX_EMPTY_FALLBACK => {
        id: "lifecycle.mailbox.empty_fallback", owner: "node.mailbox", category: CompatibilityPolling,
        duration: "fixed 10ms", arm: "third-party mailbox is empty and lacks enqueue observation",
        success: "enqueue observation when supported", interrupt: "shutdown or in-flight completion",
        expiry: "retry dequeue", reset: "each empty compatibility read", external: false
    },
    MAILBOX_ERROR_BACKOFF => {
        id: "lifecycle.mailbox.error_backoff", owner: "node.mailbox", category: FailureBackoff,
        duration: "fixed 1s", arm: "mailbox dequeue fails",
        success: "backoff deadline", interrupt: "node shutdown", expiry: "retry dequeue",
        reset: "new dequeue failure", external: false
    },
    INFLIGHT_TTL_SWEEP => {
        id: "lifecycle.dedup.inflight_ttl_sweep", owner: "node.dedup + wasm resident region", category: CompatibilityPolling,
        duration: "fixed 5s", arm: "EXPLICIT Reply may be parked indefinitely (RFC-0323 §7)",
        success: "sweep tick", interrupt: "node shutdown",
        expiry: "evict aged InFlight + outstanding-reply entries and Component invocation tokens", reset: "each sweep tick",
        external: false
    },
    PEER_SEND_BACKOFF => {
        id: "outbound.peer.send_backoff", owner: "peer_gate", category: FailureBackoff,
        duration: "payload retry policy", arm: "transient peer send fails",
        success: "backoff deadline", interrupt: "send future cancellation",
        expiry: "retry send", reset: "successful send or new request", external: false
    },
    PEER_RPC_AUTHORIZATION_RECHECK => {
        id: "peer.rpc.authorization_recheck", owner: "peer_gate", category: FailureDeadline,
        duration: "bounded by the current RPC grant", arm: "authenticated RPC pending",
        success: "operation completed", interrupt: "caller or channel cancelled",
        expiry: "recheck authorization or reject the operation", reset: "fresh authorization only", external: false
    },
    RTC_PINNED_SEND_DEADLINE => {
        id: "rtc.pinned_send_deadline", owner: "rtc", category: FailureDeadline,
        duration: "bounded by the current RPC grant", arm: "authenticated RPC pending",
        success: "operation completed", interrupt: "caller or channel cancelled",
        expiry: "recheck authorization or reject the operation", reset: "fresh authorization only", external: false
    },
    PEER_RPC_AUTHORIZATION_EXPIRY => {
        id: "peer.rpc.authorization_expiry", owner: "peer_gate", category: FailureDeadline,
        duration: "until the existing authorization expires", arm: "renewal requested",
        success: "fresh verified authorization", interrupt: "call terminated",
        expiry: "fail the pending request", reset: "verified reauthorization only", external: false
    },
    RELAY_PIN_EXPIRY => {
        id: "relay.rpc.pin_expiry", owner: "relay", category: FailureDeadline,
        duration: "remaining authenticated authorization lifetime", arm: "relay send pending",
        success: "relay write complete", interrupt: "channel retired",
        expiry: "cancel pinned send", reset: "new authorized operation", external: false
    },
    PEER_REQUEST_DEADLINE => {
        id: "outbound.peer.request", owner: "peer_gate", category: FailureDeadline,
        duration: "caller absolute RPC deadline", arm: "peer request preflight starts",
        success: "preflight, send, and response path completes", interrupt: "caller cancellation or completion",
        expiry: "remove pending correlation; return TimedOut before submission or DeliveryUncertain after possible submission; preserve the transport", reset: "new request only", external: false
    },
    PEER_RPC_CHANNEL_DEADLINE => {
        id: "outbound.peer.rpc_channel", owner: "peer_gate", category: FailureDeadline,
        duration: "caller absolute RPC deadline", arm: "host prepares a peer business channel",
        success: "a healthy RPC lane is available", interrupt: "host cancellation or completion",
        expiry: "return TimedOut", reset: "new preparation only", external: false
    },
    HOST_REQUEST_DEADLINE => {
        id: "outbound.host.request", owner: "host_transport", category: FailureDeadline,
        duration: "caller absolute RPC deadline", arm: "host request lane lookup starts",
        success: "lane admission, send, and response path completes", interrupt: "caller cancellation or completion",
        expiry: "remove pending correlation; return TimedOut before local queue submission or DeliveryUncertain afterwards", reset: "new request only", external: false
    },
    OUTBOUND_TELL_DEADLINE => {
        id: "outbound.tell", owner: "outbound_gate", category: FailureDeadline,
        duration: "default Tell send budget", arm: "Tell readiness/preflight starts",
        success: "Tell submission completes", interrupt: "caller cancellation or completion",
        expiry: "return timeout without starting a new budget", reset: "new Tell only", external: false
    },
    OUTBOUND_DATA_CHUNK_DEADLINE => {
        id: "outbound.data_chunk", owner: "outbound_gate", category: FailureDeadline,
        duration: "default DataStream chunk send budget", arm: "DataStream readiness/preflight starts",
        success: "chunk submission completes", interrupt: "caller cancellation or completion",
        expiry: "return timeout without starting a new budget", reset: "new chunk only", external: false
    },
    RUNTIME_CALL_PREFLIGHT => {
        id: "context.call.preflight", owner: "runtime_context", category: FailureDeadline,
        duration: "caller absolute RPC deadline", arm: "native call session validation starts",
        success: "session is current and active", interrupt: "caller cancellation",
        expiry: "return timeout before gate dispatch", reset: "inherits call entry deadline; never reset", external: false
    },
    RUNTIME_TELL_PREFLIGHT => {
        id: "context.tell.preflight", owner: "runtime_context", category: FailureDeadline,
        duration: "default Tell send budget", arm: "Tell readiness/session validation starts",
        success: "session is current and active", interrupt: "caller cancellation",
        expiry: "return timeout before gate dispatch", reset: "inherits Tell entry budget; never reset", external: false
    },
    RUNTIME_DATA_CHUNK_PREFLIGHT => {
        id: "context.data_chunk.preflight", owner: "runtime_context", category: FailureDeadline,
        duration: "default DataStream chunk send budget", arm: "DataStream readiness/session validation starts",
        success: "session is current and active", interrupt: "caller cancellation",
        expiry: "return timeout before gate dispatch", reset: "inherits chunk entry budget; never reset", external: false
    },
    PEER_PENDING_RECOVERY_GRACE => {
        id: "outbound.peer.pending_recovery_grace", owner: "peer_gate", category: BusinessHysteresis,
        duration: "PENDING_RECOVERY_GRACE", arm: "an authoritative peer snapshot loses sendability",
        success: "the same peer becomes sendable again", interrupt: "peer recovery or gate shutdown",
        expiry: "release pending RPC response waits without closing the destination transport",
        reset: "each distinct sendability falling edge", external: false
    },
    #[cfg(test)]
    PEER_TEST_EVENT_DELAY => {
        id: "outbound.peer.test_event_delay", owner: "peer_gate tests", category: ProtocolSchedule,
        duration: "test-chosen delay", arm: "a test schedules a projection/readiness event",
        success: "delay elapses and the scheduled event fires", interrupt: "test cancellation",
        expiry: "fire the scheduled test event", reset: "each scheduled event", external: false
    },
    PEER_TRANSPORT_CREATE => {
        id: "transport.peer.create", owner: "peer_transport", category: FailureDeadline,
        duration: "one absolute ConnectionFlight deadline", arm: "transport flight is created",
        success: "flight publishes or fails", interrupt: "close or creator cancellation",
        expiry: "release creator ownership and fail", reset: "replacement flight only", external: false
    },
    PEER_TRANSPORT_HEALTH => {
        id: "transport.peer.health", owner: "peer_transport", category: ProtocolSchedule,
        duration: "test-utils configured interval", arm: "test health checker starts",
        success: "health sample tick", interrupt: "task cancellation",
        expiry: "sample transport health", reset: "configured interval only", external: false
    },
    WIRE_POOL_CONNECT_BACKOFF => {
        id: "transport.wire_pool.connect_backoff", owner: "wire_pool", category: FailureBackoff,
        duration: "wire connection retry policy", arm: "wire creation attempt fails",
        success: "backoff deadline", interrupt: "pool close",
        expiry: "retry wire creation", reset: "successful connection or new flight", external: false
    },
    WIRE_POOL_CONNECT_ATTEMPT => {
        id: "transport.wire_pool.connect_attempt", owner: "wire_pool", category: FailureDeadline,
        duration: "WIRE_CONNECT_ATTEMPT_TIMEOUT", arm: "one physical wire connect starts",
        success: "wire connect future completes", interrupt: "pool close",
        expiry: "classify attempt as failed and continue policy", reset: "new physical attempt only", external: false
    },
    WASM_RECOVERY_INITIALIZATION => {
        id: "wasm.recovery.initialization", owner: "wasm_host", category: FailureDeadline,
        duration: "4 * WasmRuntimeLimits.invocation_timeout", arm: "Runner begins replacement Store recovery",
        success: "replacement Guest is serviceable", interrupt: "ordered workload stop",
        expiry: "discard the replacement and report unavailable", reset: "next recovery attempt", external: false
    },
    WASM_RECOVERY_QUOTA_WAIT => {
        id: "wasm.recovery.quota_wait", owner: "wasm_host", category: FailureDeadline,
        duration: "WasmRuntimeLimits.invocation_timeout", arm: "replacement Store awaits process admission",
        success: "a quota permit is acquired", interrupt: "ordered workload stop",
        expiry: "reject this recovery attempt with a retryable quota error", reset: "next recovery attempt", external: false
    },
    WASM_INSTANTIATION => {
        id: "wasm.instantiation", owner: "wasm_host", category: FailureDeadline,
        duration: "WasmRuntimeLimits.invocation_timeout", arm: "component instantiation starts",
        success: "component instantiates", interrupt: "host cancellation",
        expiry: "fail and poison store", reset: "new store only", external: false
    },
    WASM_GUEST_INVOCATION => {
        id: "wasm.guest_invocation", owner: "wasm_host", category: FailureDeadline,
        duration: "WasmRuntimeLimits.invocation_timeout capped by the request scope", arm: "guest entry starts",
        success: "guest entry returns", interrupt: "host cancellation",
        expiry: "interrupt and poison store", reset: "each guest entry", external: false
    },
    WASM_EGRESS_DEADLINE => {
        id: "wasm.egress_deadline", owner: "egress_broker", category: FailureDeadline,
        duration: "earliest of permit expiry, the 5s operation cap, and the request scope deadline", arm: "authorized egress starts",
        success: "egress completes with an active grant", interrupt: "permit revocation or request scope cancellation",
        expiry: "cancel the wait and discard the result", reset: "each authorized operation", external: false
    },
    WASM_RESIDENT_DISPATCH => {
        id: "wasm.resident_dispatch", owner: "wasm_host_v2", category: FailureDeadline,
        duration: "dispatch and invocation timeouts capped by the request scope", arm: "resident-region dispatch starts",
        success: "region reports completion", interrupt: "generation replacement or shutdown",
        expiry: "emit generation-tagged deadline", reset: "new region only", external: false
    },
    WEBRTC_PEER_SENDABLE => {
        id: "webrtc.coordinator.peer_sendable", owner: "webrtc_coordinator", category: FailureDeadline,
        duration: "caller readiness timeout", arm: "send waits for current ready session",
        success: "state event plus authoritative ready check", interrupt: "event stream close",
        expiry: "return no sendable session", reset: "new send wait only", external: false
    },
    WEBRTC_ACTR_AUTHENTICATION => {
        id: "webrtc.actr_authentication", owner: "webrtc_session", category: FailureDeadline,
        duration: "Actr handshake budget, then the verified credential lifetime", arm: "reliable DataChannel starts or verifies its Actr exchange",
        success: "mutual authentication and key confirmation", interrupt: "reliable lane retirement",
        expiry: "close the reliable lane and invalidate the secure generation", reset: "new physical session", external: false
    },
    WEBRTC_PEER_INBOUND_ADMISSION => {
        id: "webrtc.coordinator.peer_inbound_admission", owner: "webrtc_coordinator", category: FailureDeadline,
        duration: "INBOUND_ADMISSION_WAIT (one lane/generation grace window)",
        arm: "first inbound message from a generation sees no admitted sendable generation",
        success: "exact generation becomes sendable", interrupt: "session cancellation or gate stream close",
        expiry: "drop the inbound message and release the lane pump", reset: "new lane/generation admission window", external: false
    },
    WEBRTC_PEER_RECOVERY_DEADLINE => {
        id: "webrtc.coordinator.peer_recovery_deadline", owner: "peer_recovery", category: FailureDeadline,
        duration: "NETWORK_RECOVERY_TIMEOUT (the authoritative total recovery budget)", arm: "an exact peer session enters Recovering",
        success: "verified recovery, explicit failure, transport close, or session replacement",
        interrupt: "matching recovery transition or coordinator shutdown",
        expiry: "enqueue identity-checked teardown for the exact stale session",
        reset: "new session/recovery revision only; duplicate facts never extend it", external: false
    },
    WEBRTC_ICE_RESTART_WAIT => {
        id: "webrtc.coordinator.ice_restart_wait", owner: "webrtc_coordinator", category: FailureDeadline,
        duration: "REMOTE_REQUEST_WAKE_GRACE (500ms) or ICE_RESTART_ATTEMPT_TIMEOUT (10s)", arm: "ICE restart attempt awaits committed connected state; an attempt-1 remote wake may arm the short grace",
        success: "state event plus authoritative state", interrupt: "restart wake or session replacement",
        expiry: "classify grace or attempt timeout", reset: "new restart attempt or matching Answer", external: false
    },
    SIGNALING_CONNECT => {
        id: "signaling.connect", owner: "signaling_client", category: FailureDeadline,
        duration: "configured connect timeout", arm: "WebSocket connect starts",
        success: "WebSocket handshake", interrupt: "generation invalidation",
        expiry: "fail current connect generation", reset: "new generation only", external: false
    },
    SIGNALING_INBOUND_RETRY_BACKOFF => {
        id: "signaling.inbound.retry_backoff", owner: "signaling_router", category: FailureBackoff,
        duration: "bounded exponential backoff, 50ms doubling to a 1s cap",
        arm: "the sole RTC signaling consumer observes the inbound queue close or a receive error",
        success: "backoff deadline", interrupt: "router shutdown",
        expiry: "retry receive on the (possibly replaced) inbound queue",
        reset: "a received envelope", external: false
    },
    SIGNALING_REQUEST_RESPONSE => {
        id: "signaling.request_response", owner: "signaling_client", category: FailureDeadline,
        duration: "RESPONSE_TIMEOUT_SECS", arm: "signaling request awaits correlated response",
        success: "response oneshot", interrupt: "disconnect or waiter cancellation",
        expiry: "remove waiter and return timeout", reset: "new request only", external: false
    },
    SIGNALING_PING_SCHEDULE => {
        id: "signaling.ping_schedule", owner: "signaling_client", category: ProtocolSchedule,
        duration: "PING_INTERVAL_SECS", arm: "committed signaling generation starts ping task",
        success: "protocol tick", interrupt: "disconnect or generation replacement",
        expiry: "send ping", reset: "new committed generation", external: false
    },
    SIGNALING_SEND => {
        id: "signaling.send", owner: "signaling_client", category: FailureDeadline,
        duration: "SIGNALING_SEND_TIMEOUT_SECS or probe budget", arm: "WebSocket message/ping send starts",
        success: "sink send completes", interrupt: "disconnect or generation replacement",
        expiry: "fail send and trigger recovery", reset: "new send only", external: false
    },
    SIGNALING_DISCONNECT_LOCK => {
        id: "signaling.disconnect_lock", owner: "signaling_client", category: FailureDeadline,
        duration: "one absolute disconnect teardown deadline", arm: "disconnect starts",
        success: "ownership lock acquired", interrupt: "disconnect cancellation",
        expiry: "skip blocked resource and continue teardown", reset: "one disconnect operation", external: false
    },
    SIGNALING_DISCONNECT_CLOSE => {
        id: "signaling.disconnect_close", owner: "signaling_client", category: FailureDeadline,
        duration: "remaining absolute disconnect teardown deadline", arm: "disconnect closes WebSocket sink",
        success: "close frame completes", interrupt: "socket drop",
        expiry: "drop sink and continue teardown", reset: "one signaling generation", external: false
    },
    SIGNALING_CONNECTED_WAIT => {
        id: "signaling.connected_wait", owner: "signaling_client", category: FailureDeadline,
        duration: "caller-provided connected deadline", arm: "caller waits for signaling Connected",
        success: "retained connected state or state event", interrupt: "generation replacement",
        expiry: "return not connected", reset: "new wait only", external: false
    },
    SIGNALING_PROBE => {
        id: "signaling.probe", owner: "signaling_client", category: FailureDeadline,
        duration: "remaining caller probe deadline after ping send", arm: "liveness probe sends ping",
        success: "matching pong", interrupt: "disconnect or generation replacement",
        expiry: "report path unreachable", reset: "new probe only", external: false
    },
    SIGNALING_INBOUND_BACKPRESSURE => {
        id: "signaling.inbound_backpressure", owner: "signaling_client", category: FailureDeadline,
        duration: "InboundQueueConfig.backpressure_timeout", arm: "receiver enqueues unmatched/push envelope onto a full bounded inbound queue",
        success: "queue capacity granted within the deadline", interrupt: "inbound channel reset or receiver abort",
        expiry: "fail closed (drop connection and reconnect)", reset: "new enqueue only", external: false
    },
    RTC_CONTROLLER_INLINE_OPERATION => {
        id: "webrtc.controller.inline_operation", owner: "rtc_peer_controller", category: FailureDeadline,
        duration: "CONTROLLER_INLINE_OPERATION_TIMEOUT", arm: "controller starts lane/media/resource work that must precede the next state transition",
        success: "the driver operation returns", interrupt: "controller shutdown",
        expiry: "fail the API or exact readiness attempt and resume the controller loop", reset: "each inline operation", external: false
    },
    RTC_SIGNALING_DISPATCH => {
        id: "webrtc.signaling.dispatch", owner: "signaling_router", category: FailureDeadline,
        duration: "INBOUND_DISPATCH_TIMEOUT", arm: "router delegates one inbound signaling message to its peer controller",
        success: "manager/controller accepts the message", interrupt: "router shutdown",
        expiry: "drop the stalled peer dispatch without blocking unrelated peers", reset: "each inbound signaling message", external: false
    },
    RTC_CONFIGURATION_REFRESH => {
        id: "webrtc.configuration_refresh", owner: "rtc_connection_manager", category: FailureDeadline,
        duration: "CONFIGURATION_REFRESH_TIMEOUT", arm: "TURN/ICE configuration is broadcast to one peer controller",
        success: "the controller applies or rejects the configuration", interrupt: "controller termination",
        expiry: "skip the unresponsive peer and continue refreshing others", reset: "each peer refresh operation", external: false
    },
    RTC_ROLE_NEGOTIATION_WAIT => {
        id: "webrtc.role_negotiation_wait", owner: "rtc_peer_controller", category: FailureDeadline,
        duration: "ROLE_NEGOTIATION_TIMEOUT", arm: "a role-negotiation epoch sends RoleNegotiation",
        success: "matching RoleAssignment arrives", interrupt: "close or controller shutdown",
        expiry: "emit identity-checked role-negotiation deadline", reset: "new negotiation epoch only", external: false
    },
    RTC_INITIAL_CONNECTION_ATTEMPT => {
        id: "webrtc.initial_connection_attempt", owner: "rtc_peer_controller", category: FailureDeadline,
        duration: "INITIAL_CONNECTION_ATTEMPT_TIMEOUT", arm: "a fresh logical transport attempt leaves Idle",
        success: "the exact attempt becomes Sendable or terminal", interrupt: "attempt replacement or controller shutdown",
        expiry: "terminalize the exact attempt and retire its Sessions", reset: "new transport epoch only", external: false
    },
    RTC_CLOSE_ALL_DEADLINE => {
        id: "webrtc.close_all_deadline", owner: "rtc_connection_manager", category: FailureDeadline,
        duration: "CLOSE_ALL_OVERALL_TIMEOUT", arm: "close_all fences and drains the peer registry",
        success: "all controller tasks join", interrupt: "overall deadline",
        expiry: "abort and join remaining controller tasks", reset: "one close_all operation", external: false
    },
    RTC_CLOSE_PEER_DEADLINE => {
        id: "webrtc.close_peer_deadline", owner: "rtc_connection_manager", category: FailureDeadline,
        duration: "CLOSE_PEER_OVERALL_TIMEOUT", arm: "one peer controller begins terminal close",
        success: "the controller task joins", interrupt: "peer close completion",
        expiry: "abort the controller and start explicit Session cleanup", reset: "one close_peer operation", external: false
    },
    RTC_CLOSE_PEER_FALLBACK => {
        id: "webrtc.close_peer_fallback", owner: "rtc_connection_manager", category: FailureDeadline,
        duration: "CLOSE_PEER_FALLBACK_TIMEOUT", arm: "the normal peer close deadline expires",
        success: "all retained Sessions close explicitly", interrupt: "fallback cleanup completion",
        expiry: "retire the closing tombstone and report cleanup timeout", reset: "one expired close_peer operation", external: false
    },
    RTC_LOCAL_ADDRESS_REFRESH => {
        id: "webrtc.local_address_refresh", owner: "rtc_address_monitor", category: CompatibilityPolling,
        duration: "2s production fallback (25ms in unit tests)", arm: "node-owned address monitor starts",
        success: "next interface snapshot sampled", interrupt: "node shutdown",
        expiry: "enumerate active interface addresses", reset: "fixed period", external: false
    },
    RTC_TEST_FAULT_DELAY => {
        id: "webrtc.test_fault_delay", owner: "deterministic_network", category: ProtocolSchedule,
        duration: "NetworkFault::Delay duration", arm: "a test fault delays a signaling message",
        success: "delay elapses and the message is delivered", interrupt: "test cancellation",
        expiry: "deliver the delayed message", reset: "each delayed message", external: false
    },
    RELAY_SUBMIT => {
        id: "relay.submit", owner: "relay_client", category: FailureDeadline,
        duration: "IO_TIMEOUT (5s)", arm: "relay frame enters the bounded writer queue",
        success: "writer acknowledges frame submission", interrupt: "relay session cancellation",
        expiry: "report a closed lane without replay", reset: "each submitted frame", external: false
    },
    RELAY_WARM_RECONNECT => {
        id: "relay.warm_reconnect", owner: "relay_client", category: FailureBackoff,
        duration: "5s", arm: "relay session has desired disconnected peers",
        success: "retry scan deadline", interrupt: "relay session cancellation",
        expiry: "retry a bounded batch of desired peers", reset: "after each retry scan", external: false
    },
    RELAY_RECONNECT_BACKOFF => {
        id: "relay.reconnect_backoff", owner: "relay_client", category: FailureBackoff,
        duration: "250ms exponential backoff with jitter capped at 30s", arm: "relay socket or discovery fails",
        success: "backoff deadline", interrupt: "node shutdown",
        expiry: "retry relay discovery and authentication", reset: "healthy session resets delay", external: false
    },
    RELAY_SOCKET_CONNECT => {
        id: "relay.socket_connect", owner: "relay_client", category: FailureDeadline,
        duration: "CONNECT_TIMEOUT (15s)", arm: "outbound WebSocket handshake begins",
        success: "WebSocket handshake completes", interrupt: "node shutdown",
        expiry: "close failed attempt and retry", reset: "each socket attempt", external: false
    },
    RELAY_AUTHENTICATION => {
        id: "relay.authentication", owner: "relay_client", category: FailureDeadline,
        duration: "IO_TIMEOUT (5s)", arm: "relay hello is written or welcome is awaited",
        success: "hello submission or authenticated welcome", interrupt: "node shutdown",
        expiry: "reject the unauthenticated session", reset: "each authentication phase", external: false
    },
    RELAY_SOCKET_WRITE => {
        id: "relay.socket_write", owner: "relay_client", category: FailureDeadline,
        duration: "IO_TIMEOUT (5s)", arm: "queued relay frame reaches socket writer",
        success: "socket write completes", interrupt: "relay session cancellation",
        expiry: "close failed session and resolve writer acknowledgement", reset: "each socket write", external: false
    },
    RELAY_SOCKET_SHUTDOWN => {
        id: "relay.socket_shutdown", owner: "relay_client", category: FailureDeadline,
        duration: "1s", arm: "relay writer shuts down",
        success: "WebSocket close completes", interrupt: "writer completion",
        expiry: "drop unfinished socket close", reset: "once per socket", external: false
    },
    RELAY_IDENTITY_POLL => {
        id: "relay.identity_poll", owner: "relay_client", category: CompatibilityPolling,
        duration: "1s", arm: "authenticated relay session begins",
        success: "current session identity snapshot is checked", interrupt: "relay session cancellation",
        expiry: "replace a rebound or renewed credential session", reset: "fixed period", external: false
    },
    RELAY_SESSION_READY => {
        id: "relay.session_ready", owner: "relay_client", category: FailureDeadline,
        duration: "CONNECT_TIMEOUT (15s)", arm: "peer dial awaits an authenticated relay socket",
        success: "authenticated socket becomes available", interrupt: "node shutdown",
        expiry: "return a bounded pre-send failure", reset: "each peer dial", external: false
    },
    RELAY_CHANNEL_CONNECT => {
        id: "relay.channel_connect", owner: "relay_client", category: FailureDeadline,
        duration: "CONNECT_TIMEOUT (15s)", arm: "peer connect request is submitted",
        success: "peer-acknowledged Connected response", interrupt: "node shutdown",
        expiry: "remove pending request and fail the channel attempt", reset: "each connect request", external: false
    },
    TRANSPORT_HANDOVER => {
        id: "transport.handover", owner: "dest_transport", category: FailureDeadline,
        duration: "3s", arm: "reliable stream prefers a different healthy route",
        success: "peer acknowledges the old-route barrier", interrupt: "send future cancellation",
        expiry: "retain the old route and cache the negative probe", reset: "each uncached handover probe", external: false
    },
    TRANSPORT_HANDOVER_ACK => {
        id: "transport.handover_ack", owner: "handover_book", category: FailureDeadline,
        duration: "1s", arm: "an ordered receive pump observes a barrier",
        success: "acknowledgement submits on an existing route", interrupt: "receive task cancellation",
        expiry: "drop the acknowledgement without dialing", reset: "each received barrier", external: false
    },
    EXTERNAL_ICE_CANDIDATE_SELECTION => {
        id: "external.webrtc.ice_candidate_selection", owner: "webrtc_ice", category: ProtocolSelection,
        duration: "WebRtcAdvancedConfig host/srflx/prflx/relay waits", arm: "SettingEngine is configured",
        success: "candidate meeting selection policy", interrupt: "ICE generation cancellation",
        expiry: "admit next configured candidate class", reset: "new ICE generation", external: true
    },
    EXTERNAL_WASMTIME_EPOCH_TICK => {
        id: "external.wasmtime.epoch_tick", owner: "wasmtime_engine", category: ProtocolSchedule,
        duration: "WasmRuntimeLimits.epoch_tick", arm: "EpochTicker thread starts",
        success: "ticker thread wake", interrupt: "EpochTicker drop/unpark",
        expiry: "increment Wasmtime engine epoch", reset: "fixed configured schedule", external: true
    }
}

#[cfg(feature = "test-utils")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TestTimerObservation {
    pub(crate) armed: u64,
    pub(crate) finished: u64,
    pub(crate) expired: u64,
}

#[cfg(feature = "test-utils")]
type TestTimerObservations =
    std::sync::Mutex<std::collections::HashMap<&'static str, TestTimerObservation>>;

#[cfg(feature = "test-utils")]
fn test_timer_observations() -> &'static TestTimerObservations {
    static OBSERVATIONS: std::sync::OnceLock<TestTimerObservations> = std::sync::OnceLock::new();
    OBSERVATIONS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(feature = "test-utils")]
pub(crate) fn test_timer_observation(id: &str) -> TestTimerObservation {
    test_timer_observations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(id)
        .copied()
        .unwrap_or_default()
}

fn trace_armed(definition: TimerDefinition, duration: Duration, deadline: Instant) {
    #[cfg(feature = "test-utils")]
    {
        let mut observations = test_timer_observations()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        observations.entry(definition.id).or_default().armed += 1;
    }
    tracing::trace!(
        timer_id = definition.id,
        timer_category = definition.category.as_str(),
        timer_owner = definition.owner,
        ?duration,
        ?deadline,
        "timer armed"
    );
}

fn trace_finished(definition: TimerDefinition, started: Instant, deadline: Instant, expired: bool) {
    #[cfg(feature = "test-utils")]
    {
        let mut observations = test_timer_observations()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let observation = observations.entry(definition.id).or_default();
        observation.finished += 1;
        observation.expired += u64::from(expired);
    }
    tracing::trace!(
        timer_id = definition.id,
        timer_category = definition.category.as_str(),
        timer_owner = definition.owner,
        ?deadline,
        elapsed = ?started.elapsed(),
        expired,
        "timer finished"
    );
}

/// A sleep future that records arm and expiry under its inventory identity.
pub(crate) struct AuditedSleep {
    inner: Pin<Box<tokio::time::Sleep>>,
    definition: TimerDefinition,
    started: Instant,
    deadline: Instant,
    finished: bool,
}

impl Future for AuditedSleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().get_mut();
        match this.inner.as_mut().poll(cx) {
            Poll::Ready(()) => {
                if !this.finished {
                    this.finished = true;
                    trace_finished(this.definition, this.started, this.deadline, true);
                }
                Poll::Ready(())
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub(crate) fn sleep(definition: TimerDefinition, duration: Duration) -> AuditedSleep {
    let started = Instant::now();
    let deadline = started + duration;
    trace_armed(definition, duration, deadline);
    AuditedSleep {
        inner: Box::pin(tokio::time::sleep_until(deadline)),
        definition,
        started,
        deadline,
        finished: false,
    }
}

pub(crate) fn sleep_until(definition: TimerDefinition, deadline: Instant) -> AuditedSleep {
    let started = Instant::now();
    trace_armed(
        definition,
        deadline.saturating_duration_since(started),
        deadline,
    );
    AuditedSleep {
        inner: Box::pin(tokio::time::sleep_until(deadline)),
        definition,
        started,
        deadline,
        finished: false,
    }
}

pub(crate) async fn timeout<F>(
    definition: TimerDefinition,
    duration: Duration,
    future: F,
) -> Result<F::Output, tokio::time::error::Elapsed>
where
    F: Future,
{
    let started = Instant::now();
    let deadline = started + duration;
    trace_armed(definition, duration, deadline);
    let result = tokio::time::timeout_at(deadline, future).await;
    trace_finished(definition, started, deadline, result.is_err());
    result
}

pub(crate) async fn timeout_at<F>(
    definition: TimerDefinition,
    deadline: Instant,
    future: F,
) -> Result<F::Output, tokio::time::error::Elapsed>
where
    F: Future,
{
    let started = Instant::now();
    trace_armed(
        definition,
        deadline.saturating_duration_since(started),
        deadline,
    );
    let result = tokio::time::timeout_at(deadline, future).await;
    trace_finished(definition, started, deadline, result.is_err());
    result
}

pub(crate) struct AuditedInterval {
    inner: tokio::time::Interval,
    definition: TimerDefinition,
    period: Duration,
}

impl AuditedInterval {
    pub(crate) fn set_missed_tick_behavior(&mut self, behavior: MissedTickBehavior) {
        self.inner.set_missed_tick_behavior(behavior);
    }

    pub(crate) async fn tick(&mut self) -> Instant {
        let started = Instant::now();
        let tick = self.inner.tick().await;
        trace_finished(self.definition, started, tick, true);
        tick
    }
}

pub(crate) fn interval(definition: TimerDefinition, period: Duration) -> AuditedInterval {
    trace_armed(definition, period, Instant::now() + period);
    AuditedInterval {
        inner: tokio::time::interval(period),
        definition,
        period,
    }
}

impl Drop for AuditedInterval {
    fn drop(&mut self) {
        tracing::trace!(
            timer_id = self.definition.id,
            timer_category = self.definition.category.as_str(),
            timer_owner = self.definition.owner,
            period = ?self.period,
            "timer interval dropped"
        );
    }
}

/// Register an equivalent timer owned by a dependency at its configuration
/// boundary. The dependency still owns the clock; this call makes its policy
/// classification and configured duration observable.
pub(crate) fn register_external(definition: TimerDefinition, duration: Duration) {
    debug_assert!(definition.external);
    tracing::trace!(
        timer_id = definition.id,
        timer_category = definition.category.as_str(),
        timer_owner = definition.owner,
        ?duration,
        "external timer registered"
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;

    #[test]
    fn timer_category_names_are_stable() {
        assert_eq!(
            [
                TimerCategory::BusinessHysteresis.as_str(),
                TimerCategory::ProtocolSelection.as_str(),
                TimerCategory::ProtocolSchedule.as_str(),
                TimerCategory::RetentionExpiry.as_str(),
                TimerCategory::FailureDeadline.as_str(),
                TimerCategory::FailureBackoff.as_str(),
                TimerCategory::CompatibilityPolling.as_str(),
                TimerCategory::CompatibilityDebounce.as_str(),
            ],
            [
                "business_hysteresis",
                "protocol_selection",
                "protocol_schedule",
                "retention_expiry",
                "failure_deadline",
                "failure_backoff",
                "compatibility_polling",
                "compatibility_debounce",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn audited_interval_forwards_tick_policy_and_external_registration() {
        let mut ticker = interval(ids::MAILBOX_DEPTH_FALLBACK, Duration::from_secs(1));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let first_tick = ticker.tick().await;
        assert_eq!(first_tick, Instant::now());
        drop(ticker);

        register_external(
            ids::EXTERNAL_ICE_CANDIDATE_SELECTION,
            Duration::from_secs(2),
        );
        register_external(ids::EXTERNAL_WASMTIME_EPOCH_TICK, Duration::from_millis(1));
    }

    fn rust_files(root: &Path, output: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(root).expect("read source directory") {
            let path = entry.expect("read source entry").path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "test_support") {
                    continue;
                }
                rust_files(&path, output);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("_tests.rs"))
            {
                output.push(path);
            }
        }
    }

    #[test]
    fn inv24_inventory_metadata_is_complete_and_unique() {
        let mut stable_ids = HashSet::new();
        let mut symbols = HashSet::new();
        for entry in ids::ALL {
            assert!(
                stable_ids.insert(entry.id),
                "duplicate timer ID: {}",
                entry.id
            );
            assert!(
                symbols.insert(entry.symbol),
                "duplicate timer symbol: {}",
                entry.symbol
            );
            for (field, value) in [
                ("id", entry.id),
                ("owner", entry.owner),
                ("duration_source", entry.duration_source),
                ("arm_condition", entry.arm_condition),
                ("success_signal", entry.success_signal),
                ("interrupt_source", entry.interrupt_source),
                ("expiry_effect", entry.expiry_effect),
                ("reset_rule", entry.reset_rule),
            ] {
                assert!(
                    !value.trim().is_empty(),
                    "{} missing for {}",
                    field,
                    entry.symbol
                );
            }
        }
    }

    /// Return the flattened `use` statement that pulls `Instant` out of
    /// `std`, if the file has one.
    ///
    /// Import lists are collapsed to a single whitespace-free string first, so
    /// every nesting shape is covered: `use std::time::Instant;`,
    /// `use std::time::{Duration, Instant};` and the rustfmt-wrapped
    /// `use std::{sync::Arc, time::{Duration, Instant}};` all match.
    fn std_instant_import(source: &str) -> Option<String> {
        let mut statement: Option<String> = None;
        for line in source.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if statement.is_none()
                && !trimmed.starts_with("use ")
                && !trimmed.starts_with("pub use")
            {
                continue;
            }
            statement.get_or_insert_with(String::new).push_str(trimmed);
            if !trimmed.ends_with(';') {
                continue;
            }
            let flattened: String = statement
                .take()
                .expect("statement accumulator is populated")
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            if (flattened.starts_with("usestd::") || flattened.starts_with("pubusestd::"))
                && flattened.contains("Instant")
            {
                return Some(flattened);
            }
        }
        None
    }

    #[test]
    fn inv24_production_timer_calls_and_inventory_do_not_drift() {
        let source_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let facade = source_root.join("timer.rs");
        let mut files = Vec::new();
        rust_files(&source_root, &mut files);

        let forbidden = [
            "tokio::time::sleep(",
            "tokio::time::sleep_until(",
            "tokio::time::interval(",
            "tokio::time::interval_at(",
            "tokio::time::timeout(",
            "tokio::time::timeout_at(",
        ];

        // The forbidden list above only governs "how long until"; this list
        // governs "how long since". The facade arms every production deadline
        // on `tokio::time`, so a file that also reads `std::time::Instant`
        // splits its decisions across two clocks: under a paused clock the
        // deadline side advances and the elapsed side does not. That is how a
        // passive `elapsed() >= TIMEOUT` predicate silently became untestable.
        //
        // The bar for an exemption is not "this timestamp does not decide
        // whether recovery happens" — it is "this timestamp never has to be
        // observed alongside the recovery flow in a test". A record that
        // merely rides along on the teardown path still has to age in step
        // with it, or a paused clock freezes half the picture. Exemption
        // reasons are asserted to stay accurate: a removed file fails this
        // test rather than leaving the list to rot.
        let wall_clock_exempt = [
            (
                "dispatch/conflict_key.rs",
                "process-uptime origin for span correlation only; never gates a lifecycle transition",
            ),
            (
                "inbound/media_frame_registry.rs",
                "measures per-sample dispatch latency for logging; no lifecycle decision",
            ),
            (
                "lifecycle/dedup.rs",
                "request-id dedup TTL; independent of connection or recovery state",
            ),
            (
                "lifecycle/outstanding_replies.rs",
                "EXPLICIT reply gauge + TTL sweep; independent of connection or recovery state",
            ),
            (
                "lifecycle/recovery_policy/translate_bench.rs",
                "benchmark harness throughput measurement; must observe real elapsed time",
            ),
            (
                "oci/supervisor.rs",
                "standalone supervisor process uses blocking subprocess waits and has no Hyper Tokio clock",
            ),
            (
                "transport/lane.rs",
                "fragment reassembly TTL on the inbound path; not a recovery predicate",
            ),
            (
                "verify/cert_cache.rs",
                "certificate cache freshness; deliberately tracks real elapsed time",
            ),
            (
                "wire/webrtc/test_runtime.rs",
                "webrtc Runtime methods require std::time::Instant; this adapter forwards that upstream clock contract and never makes an Actr lifecycle decision",
            ),
            (
                "wire/webrtc/rtc/fault.rs",
                "the instrumented webrtc Runtime must preserve upstream std::time::Instant method signatures; PolicyClock owns Actr recovery deadlines",
            ),
            (
                "wire/webrtc/rtc/media.rs",
                "the test-only RtpSender mock implements the upstream get_stats(std::time::Instant) signature and never gates lifecycle state",
            ),
            (
                "wire/webrtc/rtc/peer/effects.rs",
                "webrtc get_stats() requires a std::time::Instant report stamp; the report is observation-only and never gates sendability or recovery",
            ),
        ];

        let mut production = String::new();
        let mut violations = Vec::new();
        let mut wall_clock_violations = Vec::new();
        let mut bridge_violations = Vec::new();
        let mut exemptions_seen = HashSet::new();
        for path in files {
            if path == facade {
                continue;
            }
            let source = fs::read_to_string(&path).expect("read Rust source");
            for (line_index, line) in source.lines().enumerate() {
                if forbidden.iter().any(|needle| line.contains(needle))
                    && !line.trim_start().starts_with("///")
                    && !line.trim_start().starts_with("//!")
                {
                    violations.push(format!(
                        "{}:{}: {}",
                        path.display(),
                        line_index + 1,
                        line.trim()
                    ));
                }
            }

            let relative = path
                .strip_prefix(&source_root)
                .expect("production source lives under src/")
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if wall_clock_exempt.iter().any(|(file, _)| *file == relative) {
                exemptions_seen.insert(relative);
            } else {
                for (line_index, line) in source.lines().enumerate() {
                    if line.contains("std::time::Instant") && !line.trim_start().starts_with("//") {
                        wall_clock_violations.push(format!(
                            "{}:{}: {}",
                            path.display(),
                            line_index + 1,
                            line.trim()
                        ));
                    }
                }
                if let Some(import) = std_instant_import(&source) {
                    wall_clock_violations.push(format!("{}: {}", path.display(), import));
                }
            }

            // Bridging is never exempt: reinterpreting an instant from one
            // clock as the same point on the other is silently wrong the
            // moment the clocks are paused apart, and nothing errors.
            for (line_index, line) in source.lines().enumerate() {
                if (line.contains(".into_std()") || line.contains("Instant::from_std("))
                    && !line.trim_start().starts_with("//")
                {
                    bridge_violations.push(format!(
                        "{}:{}: {}",
                        path.display(),
                        line_index + 1,
                        line.trim()
                    ));
                }
            }

            production.push_str(&source);
        }
        assert!(
            violations.is_empty(),
            "raw production timers bypass the audited facade:\n{}",
            violations.join("\n")
        );
        assert!(
            wall_clock_violations.is_empty(),
            "production clock reads must stay on `tokio::time::Instant`, the same \
             time line the audited timer facade arms deadlines on. Mixing in \
             `std::time::Instant` means `tokio::time::advance` moves the deadline \
             but not the matching `elapsed()`, so recovery timeouts cannot be \
             exercised in virtual time. Import `tokio::time::Instant`, or add the \
             file to `wall_clock_exempt` with a reason if it is genuinely off the \
             connection/recovery lifecycle path:\n{}",
            wall_clock_violations.join("\n")
        );
        assert!(
            bridge_violations.is_empty(),
            "production code must not convert instants between the wall clock and \
             the Tokio clock. The two clocks share an origin only while the Tokio \
             clock runs free; once it is paused they drift apart, and a converted \
             deadline then expires immediately or never — without any error. Carry \
             the deadline on the clock it will be awaited on instead:\n{}",
            bridge_violations.join("\n")
        );
        for (file, reason) in wall_clock_exempt {
            assert!(
                exemptions_seen.contains(file),
                "stale wall-clock exemption for {} ({}): file no longer exists under src/",
                file,
                reason
            );
        }

        for entry in ids::ALL {
            let needle = format!("timer::ids::{}", entry.symbol);
            assert!(
                production.contains(&needle),
                "unused inventory entry {} ({})",
                entry.symbol,
                entry.id
            );
        }
    }
}
