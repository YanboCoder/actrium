//! WasmWorkloadV2 — the `actr:workload@0.8.0` async-world execution path.
//!
//! The sole actr:workload execution path (the 0.1.0 synchronous serial
//! world is retired — a component exporting it is rejected at load by
//! `probe_world`). Every guest entry drives the guest through a
//! `Store::run_concurrent(async |accessor| ...)` region with Accessor-based
//! host imports, so multiple distinct-key dispatches can interleave at their
//! host-import `.await` points on a single instance. The M5 open-concurrency
//! runner holds the region open across a `FuturesUnordered` for real
//! same-instance concurrency; each in-flight invocation keys its `HostAbiFn`
//! by `ctx-token`.
//!
//! The host-import trait here is Accessor-based: methods are static async
//! associated functions taking `&Accessor<HostState, Self>`, and store
//! access is synchronous-only via `accessor.with(|a| ...)` (its borrow
//! cannot cross an `.await`). This is what makes several `&mut Store`
//! borrows non-overlapping across suspension points. The shape is lifted
//! directly from the Phase 0.75 `component-spike-runconcurrent` host.

use actr_config::WasiDataAccess;
use actr_framework::guest::dynclib_abi as guest_abi;
use actr_framework::guest::dynclib_abi::{
    HostCallRawV1, HostCallV1, HostDiscoverV1, HostRegisterStreamV1, HostResolveDependencyV1,
    HostSendDataChunkV1, HostTellV1, HostUnregisterStreamV1,
};
use actr_framework::{
    BackpressureEvent, Context as _, CredentialEvent, PeerEvent, WebRtcNetworkPath,
    WebRtcPeerState, WebRtcPeerStatus, WebRtcUnavailableReason,
};
use actr_protocol::prost::Message as ProstMessage;
use actr_protocol::{
    ActrError, ActrId, ActrType, ConnectionNotReadyInfo, DataChunk, Direction, MetadataEntry,
    PayloadType, RpcEnvelope,
};
use wasmtime::component::{Accessor, Component, HasData, Linker};
use wasmtime::{AsContextMut, Engine, Store};
use wasmtime_wasi::filesystem::WasiFilesystemCtx;

use super::component_bindings_v2::ActrWorkloadGuestV2;
use super::component_bindings_v2::actr::workload::host::{Host as HostImportsV2, HostWithStore};
use super::component_bindings_v2::actr::workload::types::{
    self as wit2, ActrError as WitActrError, ActrId as WitActrId, ActrType as WitActrType,
    BackpressureEvent as WitBackpressureEvent, CredentialEvent as WitCredentialEvent,
    DataChunk as WitDataChunk, Dest as WitDest, Host as TypesHostV2,
    InvocationCtx as WitInvocationCtx, PayloadType as WitPayloadType, PeerEvent as WitPeerEvent,
    RpcEnvelope as WitRpcEnvelope, WebrtcNetworkPath as WitWebrtcNetworkPath,
    WebrtcPeerState as WitWebrtcPeerState, WebrtcPeerStatus as WitWebrtcPeerStatus,
    WebrtcUnavailableReason as WitWebrtcUnavailableReason,
};
use super::error::{WasmError, WasmResult};
use super::host::{ActiveEgress, CallerRuntimeFuture, EgressIds, HostState, epoch_deadline_ticks};
use super::runtime_limits::{
    EpochTicker, QuotaPermit, StorePermit, acquire_instantiate, acquire_invocation, acquire_store,
    quota_release_snapshot, record_instantiate_failure, record_timeout,
    wait_for_quota_release_after,
};
use crate::config::{WasiDataGrant, WasmRuntimeLimits};
use crate::executor::{ActrCmd, LifecyclePhase};
use crate::package_runtime::{WASI_DATA_READ_ONLY, WASI_DATA_READ_WRITE};
use crate::request_scope::RequestScope;
use crate::workload::{
    HostAbiFn, HostOperation, HostOperationResult, InvocationContext, PackageHookEvent,
};
use actr_protocol::ActrResult;
use bytes::Bytes;
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, poll_fn};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use std::collections::HashMap;
use std::future::Future as _;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::Duration;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc, oneshot};
use tracing::Instrument as _;

/// Reserved guest return value for a successful EXPLICIT dispatch whose reply
/// is still owned by a movable reply handle. Keep byte-for-byte identical to
/// `crates/actr-framework/src/guest/wasm/adapter.rs`; protobuf wire payloads cannot
/// start with NUL (field tags are positive), so this sentinel cannot collide
/// with a valid encoded protobuf response.
const DEFERRED_REPLY_SENTINEL: &[u8] = b"\0ACTR_DEFERRED_REPLY\0";

// ─────────────────────────────────────────────────────────────────────────────
// HasData projection + host-import Accessor trait
// ─────────────────────────────────────────────────────────────────────────────

// `type Data<'a> = &'a mut HostState` means "give the Accessor host methods
// `&mut HostState`". Required by the wasmtime 46 async binding shape.
impl HasData for HostState {
    type Data<'a> = &'a mut HostState;
}

// `types` is a types-only interface; bindgen still emits a marker `Host`
// trait the host state must implement. Empty impl satisfies the linker.
impl TypesHostV2 for HostState {}

// Store-less marker trait (imports needing only `self`). The blanket
// `impl Host for &mut T` needs this to exist; empty impl suffices.
impl HostImportsV2 for HostState {
    fn reply_sync(
        &mut self,
        ctx_token: u64,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        let delivered = self.deliver_reply(ctx_token, Ok(Bytes::from(payload)));
        if delivered || !self.invocation_exists(ctx_token) {
            Ok(Ok(()))
        } else {
            Ok(Err(WitActrError::Internal(
                "Rust guest reply requires an inbound RPC reply context".to_string(),
            )))
        }
    }

    fn reply_error_sync(
        &mut self,
        ctx_token: u64,
        error: WitActrError,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        let delivered = self.deliver_reply(ctx_token, Err(wit_actr_error_to_proto(error)));
        if delivered || !self.invocation_exists(ctx_token) {
            Ok(Ok(()))
        } else {
            Ok(Err(WitActrError::Internal(
                "Rust guest reply requires an inbound RPC reply context".to_string(),
            )))
        }
    }
}

/// Forward a guest-initiated [`HostOperation`] through a `HostAbiFn` cloned
/// out of the per-invocation table (keyed by `ctx-token`). The `HostAbiFn`
/// is an `Arc`, cloned synchronously via `accessor.with` before this future
/// is awaited, so no store borrow is held across the `.await`.
async fn run_host_operation(
    host_abi: Option<HostAbiFn>,
    op: HostOperation,
) -> wasmtime::Result<Result<Vec<u8>, WitActrError>> {
    let Some(host_abi) = host_abi else {
        return Err(wasmtime::Error::msg(
            "host ABI bridge not installed for this ctx-token (unknown or retired invocation)",
        ));
    };
    match (host_abi)(op).await {
        HostOperationResult::Bytes(bytes) => Ok(Ok(bytes)),
        HostOperationResult::Done => Ok(Ok(Vec::new())),
        HostOperationResult::Error(error) => Ok(Err(actr_error_to_wit(error))),
        HostOperationResult::AbiError(code) => Ok(Err(actr_error_from_abi_code(code))),
    }
}

struct EgressInFlight {
    active: ActiveEgress,
    uncertain: EgressIds,
    cancelled: EgressIds,
    id: Arc<OnceLock<String>>,
    completed: bool,
}

impl EgressInFlight {
    fn new(entry: &super::host::InvocationEntry) -> Option<Self> {
        let id = Arc::new(OnceLock::new());
        let mut active = entry
            .active_egress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !active.is_empty() {
            return None;
        }
        active.push(id.clone());
        Some(Self {
            active: entry.active_egress.clone(),
            uncertain: entry.uncertain_egress.clone(),
            cancelled: entry.cancelled_egress.clone(),
            id,
            completed: false,
        })
    }

    fn complete(&mut self, result: &ActrResult<Vec<u8>>) {
        if let Err(ActrError::DeliveryUncertain { operation_id, .. }) = result
            && self.id.get() == Some(operation_id)
        {
            self.uncertain
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(operation_id.clone());
        }
        self.completed = true;
    }
}

impl Drop for EgressInFlight {
    fn drop(&mut self) {
        if !self.completed
            && let Some(id) = self.id.get()
        {
            self.cancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone());
        }
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id| !Arc::ptr_eq(id, &self.id));
    }
}

impl HostWithStore<HostState> for HostState {
    async fn call_dependency(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        alias: String,
        route: String,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, WitActrError>> {
        let Some((broker, invocation, bridge, scope, caller_runtime, guard)) =
            accessor.with(|mut a| {
                let (broker, entry) = a.get().egress_invocation(ctx_token)?;
                Some((
                    broker.clone(),
                    entry.ctx.clone(),
                    entry.host_abi.clone(),
                    entry.request_scope.clone(),
                    entry.caller_runtime.clone(),
                    EgressInFlight::new(entry),
                ))
            })
        else {
            return Ok(Err(actr_error_to_wit(
                actr_protocol::ActrError::PermissionDenied(
                    "no scoped egress for this invocation".into(),
                ),
            )));
        };
        let Some(mut guard) = guard else {
            return Ok(Err(actr_error_to_wit(ActrError::PermissionDenied(
                "an egress operation is already active".into(),
            ))));
        };
        let call = broker.actr_call(
            &invocation,
            bridge,
            &alias,
            route,
            payload,
            scope.as_deref(),
            guard.id.clone(),
        );
        let result = match caller_runtime {
            Some(runtime) => {
                CallerRuntimeFuture {
                    runtime,
                    future: Some(Box::pin(call)),
                }
                .await
            }
            None => call.await,
        };
        guard.complete(&result);
        tracing::info!(succeeded = result.is_ok(), "scoped Actr egress result");
        Ok(result.map_err(actr_error_to_wit))
    }

    async fn https_request(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        alias: String,
        body: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, WitActrError>> {
        let Some((broker, invocation, scope, caller_runtime, guard)) = accessor.with(|mut a| {
            let (broker, entry) = a.get().egress_invocation(ctx_token)?;
            Some((
                broker.clone(),
                entry.ctx.clone(),
                entry.request_scope.clone(),
                entry.caller_runtime.clone(),
                EgressInFlight::new(entry),
            ))
        }) else {
            return Ok(Err(actr_error_to_wit(
                actr_protocol::ActrError::PermissionDenied(
                    "no scoped egress for this invocation".into(),
                ),
            )));
        };
        let Some(mut guard) = guard else {
            return Ok(Err(actr_error_to_wit(ActrError::PermissionDenied(
                "an egress operation is already active".into(),
            ))));
        };
        let request = broker.https_request(
            &invocation,
            &alias,
            body,
            scope.as_deref(),
            guard.id.clone(),
        );
        // Scope deadlines use the clock of the runtime that admitted the RPC.
        let result = match caller_runtime {
            Some(runtime) => {
                CallerRuntimeFuture {
                    runtime,
                    future: Some(Box::pin(request)),
                }
                .await
            }
            None => request.await,
        };
        guard.complete(&result);
        tracing::info!(succeeded = result.is_ok(), "scoped HTTPS egress result");
        Ok(result.map_err(actr_error_to_wit))
    }

    async fn call(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        target: WitDest,
        route_key: String,
        payload: Vec<u8>,
        timeout_ms: i64,
        payload_type: WitPayloadType,
    ) -> wasmtime::Result<Result<Vec<u8>, WitActrError>> {
        let host_abi = accessor.with(|mut a| a.get().invocation_host_abi(ctx_token));
        let op = HostOperation::Call(HostCallV1 {
            route_key,
            dest: wit_dest_to_v1(&target),
            payload,
            timeout_ms,
            payload_type: wit_payload_type_to_proto(payload_type) as i32,
        });
        run_host_operation(host_abi, op).await
    }

    async fn tell(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        target: WitDest,
        route_key: String,
        payload: Vec<u8>,
        payload_type: WitPayloadType,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        let host_abi = accessor.with(|mut a| a.get().invocation_host_abi(ctx_token));
        let op = HostOperation::Tell(HostTellV1 {
            route_key,
            dest: wit_dest_to_v1(&target),
            payload,
            payload_type: wit_payload_type_to_proto(payload_type) as i32,
        });
        match run_host_operation(host_abi, op).await? {
            Ok(_) => Ok(Ok(())),
            Err(e) => Ok(Err(e)),
        }
    }

    async fn call_raw(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        target: WitActrId,
        route_key: String,
        payload: Vec<u8>,
        timeout_ms: i64,
        payload_type: WitPayloadType,
    ) -> wasmtime::Result<Result<Vec<u8>, WitActrError>> {
        let host_abi = accessor.with(|mut a| a.get().invocation_host_abi(ctx_token));
        let op = HostOperation::CallRaw(HostCallRawV1 {
            route_key,
            target: wit_actr_id_to_proto(&target),
            payload,
            timeout_ms,
            payload_type: wit_payload_type_to_proto(payload_type) as i32,
        });
        run_host_operation(host_abi, op).await
    }

    async fn reply(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        if accessor.with(|mut a| a.get().egress.is_some()) {
            return Ok(accessor.with(|mut a| {
                if a.get().deliver_reply(ctx_token, Ok(Bytes::from(payload)))
                    || !a.get().invocation_exists(ctx_token)
                {
                    Ok(())
                } else {
                    Err(WitActrError::Internal(
                        "scoped reply context is unavailable".into(),
                    ))
                }
            }));
        }
        let (host_abi, invocation_exists) = accessor.with(|mut a| {
            let state = a.get();
            (
                state.invocation_host_abi(ctx_token),
                state.invocation_exists(ctx_token),
            )
        });
        if host_abi.is_none() && !invocation_exists {
            return Ok(Ok(()));
        }
        let result = run_host_operation(host_abi, HostOperation::Reply(payload)).await?;
        if result.is_ok() {
            // Keep the token live until the guest dispatch export also
            // returns. This allows a handler to reply and then continue using
            // its context, while a moved Reply handle can still reply after
            // the export has returned.
            accessor.with(|mut a| a.get().complete_reply(ctx_token));
        }
        match result {
            Ok(_) => Ok(Ok(())),
            Err(error) => Ok(Err(error)),
        }
    }

    async fn reply_error(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        error: WitActrError,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        if accessor.with(|mut a| a.get().egress.is_some()) {
            return Ok(accessor.with(|mut a| {
                if a.get()
                    .deliver_reply(ctx_token, Err(wit_actr_error_to_proto(error)))
                    || !a.get().invocation_exists(ctx_token)
                {
                    Ok(())
                } else {
                    Err(WitActrError::Internal(
                        "scoped reply context is unavailable".into(),
                    ))
                }
            }));
        }
        let (host_abi, invocation_exists, error) = accessor.with(|mut a| {
            let state = a.get();
            (
                state.invocation_host_abi(ctx_token),
                state.invocation_exists(ctx_token),
                state.sanitize_guest_error(ctx_token, wit_actr_error_to_proto(error)),
            )
        });
        if host_abi.is_none() && !invocation_exists {
            return Ok(Ok(()));
        }
        let result = run_host_operation(host_abi, HostOperation::ReplyError(error)).await?;
        if result.is_ok() {
            // Keep the token live until the guest dispatch export also
            // returns, matching the success reply import above.
            accessor.with(|mut a| a.get().complete_reply(ctx_token));
        }
        match result {
            Ok(_) => Ok(Ok(())),
            Err(error) => Ok(Err(error)),
        }
    }

    async fn discover(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        target_type: WitActrType,
    ) -> wasmtime::Result<Result<WitActrId, WitActrError>> {
        let host_abi = accessor.with(|mut a| a.get().invocation_host_abi(ctx_token));
        let op = HostOperation::Discover(HostDiscoverV1 {
            target_type: wit_actr_type_to_proto(&target_type),
        });
        match run_host_operation(host_abi, op).await? {
            Ok(bytes) => match ActrId::decode(bytes.as_slice()) {
                Ok(id) => Ok(Ok(proto_actr_id_to_wit(&id))),
                Err(e) => Ok(Err(WitActrError::DecodeFailure(format!(
                    "host discover returned undecodable ActrId: {e}"
                )))),
            },
            Err(e) => Ok(Err(e)),
        }
    }

    async fn resolve_dependency(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        alias: String,
    ) -> wasmtime::Result<Result<WitActrType, WitActrError>> {
        let host_abi = accessor.with(|mut accessor| accessor.get().invocation_host_abi(ctx_token));
        let op = HostOperation::ResolveDependency(HostResolveDependencyV1 { alias });
        match run_host_operation(host_abi, op).await? {
            Ok(bytes) => match ActrType::decode(bytes.as_slice()) {
                Ok(actr_type) => Ok(Ok(proto_actr_type_to_wit(&actr_type))),
                Err(error) => Ok(Err(WitActrError::DecodeFailure(format!(
                    "host resolve-dependency returned undecodable ActrType: {error}"
                )))),
            },
            Err(error) => Ok(Err(error)),
        }
    }

    async fn register_stream(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        stream_id: String,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        let host_abi = accessor.with(|mut a| a.get().invocation_host_abi(ctx_token));
        let op = HostOperation::RegisterStream(HostRegisterStreamV1 {
            stream_id: stream_id.clone(),
        });
        match run_host_operation(host_abi, op).await? {
            Ok(_) => {
                accessor.with(|mut a| {
                    a.get().register_stream_context(stream_id, ctx_token);
                });
                Ok(Ok(()))
            }
            Err(e) => Ok(Err(e)),
        }
    }

    async fn unregister_stream(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        stream_id: String,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        let host_abi = accessor.with(|mut a| a.get().invocation_host_abi(ctx_token));
        let op = HostOperation::UnregisterStream(HostUnregisterStreamV1 {
            stream_id: stream_id.clone(),
        });
        match run_host_operation(host_abi, op).await? {
            Ok(_) => {
                accessor.with(|mut a| {
                    a.get().unregister_stream_context(&stream_id);
                });
                Ok(Ok(()))
            }
            Err(e) => Ok(Err(e)),
        }
    }

    async fn send_data_chunk(
        accessor: &Accessor<HostState, Self>,
        ctx_token: u64,
        target: WitDest,
        chunk: WitDataChunk,
        payload_type: WitPayloadType,
    ) -> wasmtime::Result<Result<(), WitActrError>> {
        let host_abi = accessor.with(|mut a| a.get().invocation_host_abi(ctx_token));
        let op = HostOperation::SendDataChunk(HostSendDataChunkV1 {
            dest: wit_dest_to_v1(&target),
            chunk: wit_data_chunk_to_proto(chunk),
            payload_type: wit_payload_type_to_proto(payload_type) as i32,
        });
        match run_host_operation(host_abi, op).await? {
            Ok(_) => Ok(Ok(())),
            Err(e) => Ok(Err(e)),
        }
    }

    async fn log_message(
        accessor: &Accessor<HostState, Self>,
        _ctx_token: u64,
        level: String,
        message: String,
    ) -> wasmtime::Result<()> {
        if accessor.with(|mut a| a.get().egress.is_some()) {
            return Ok(());
        }
        match level.as_str() {
            // `message` is guest-authored (the WASM guest calls the host `log`
            // import with a string it chose); relaying it is a separate
            // guest-trust question, not host payload leakage — see issue #484
            // follow-up. Suppressed via the allow-payload-logging marker.
            "error" => tracing::error!(target: "wasm-guest", "{message}"), // allow-payload-logging
            "warn" => tracing::warn!(target: "wasm-guest", "{message}"),   // allow-payload-logging
            "info" => tracing::info!(target: "wasm-guest", "{message}"),   // allow-payload-logging
            "debug" => tracing::debug!(target: "wasm-guest", "{message}"), // allow-payload-logging
            "trace" => tracing::trace!(target: "wasm-guest", "{message}"), // allow-payload-logging
            other => tracing::info!(target: "wasm-guest", level = %other, "{message}"), // allow-payload-logging
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WIT (0.6.0) ↔ actr_protocol / actr_framework translation
//
// The 0.6.0 bindgen emits its own type namespace. These helpers translate
// that namespace to the protocol/framework types and the native host-operation
// payloads still shared with DynClib.
// ─────────────────────────────────────────────────────────────────────────────

fn wit_actr_type_to_proto(t: &WitActrType) -> ActrType {
    ActrType {
        publisher: t.publisher.clone(),
        name: t.name.clone(),
        version: t.version.clone(),
    }
}

fn proto_actr_type_to_wit(t: &ActrType) -> WitActrType {
    WitActrType {
        publisher: t.publisher.clone(),
        name: t.name.clone(),
        version: t.version.clone(),
    }
}

fn wit_actr_id_to_proto(id: &WitActrId) -> ActrId {
    ActrId {
        realm: id.realm.clone(),
        serial_number: id.serial_number,
    }
}

fn proto_actr_id_to_wit(id: &ActrId) -> WitActrId {
    WitActrId {
        realm: id.realm.clone(),
        serial_number: id.serial_number,
    }
}

fn wit_connection_not_ready_info_to_proto(
    info: wit2::ConnectionNotReadyInfo,
) -> ConnectionNotReadyInfo {
    ConnectionNotReadyInfo {
        retry_after_ms: info.retry_after_ms,
    }
}

fn wit_dest_to_v1(dest: &WitDest) -> guest_abi::DestV1 {
    match dest {
        WitDest::Host => guest_abi::DestV1::host(),
        WitDest::Workload => guest_abi::DestV1::workload(),
        WitDest::Peer(id) => guest_abi::DestV1::peer(wit_actr_id_to_proto(id)),
    }
}

fn actr_error_from_abi_code(code: i32) -> WitActrError {
    match code {
        guest_abi::code::GENERIC_ERROR => WitActrError::Internal("generic ABI error".into()),
        guest_abi::code::INIT_FAILED => WitActrError::Internal("init failed".into()),
        guest_abi::code::HANDLE_FAILED => WitActrError::Internal("handle failed".into()),
        guest_abi::code::ALLOC_FAILED => WitActrError::Internal("allocation failed".into()),
        guest_abi::code::PROTOCOL_ERROR => WitActrError::DecodeFailure("protocol error".into()),
        guest_abi::code::BUFFER_TOO_SMALL => {
            WitActrError::Internal("reply buffer too small".into())
        }
        guest_abi::code::UNSUPPORTED_OP => {
            WitActrError::NotImplemented("unsupported ABI operation".into())
        }
        other => WitActrError::Internal(format!("ABI status {other}")),
    }
}

fn actr_error_to_wit(error: ActrError) -> WitActrError {
    match error {
        ActrError::Unavailable(message) => WitActrError::Unavailable(message),
        ActrError::ConnectionNotReady(info) => {
            WitActrError::ConnectionNotReady(wit2::ConnectionNotReadyInfo {
                retry_after_ms: info.retry_after_ms,
            })
        }
        ActrError::TimedOut => WitActrError::TimedOut,
        ActrError::NotFound(message) => WitActrError::NotFound(message),
        ActrError::PermissionDenied(message) => WitActrError::PermissionDenied(message),
        ActrError::InvalidArgument(message) => WitActrError::InvalidArgument(message),
        ActrError::UnknownRoute(message) => WitActrError::UnknownRoute(message),
        ActrError::DependencyNotFound {
            service_name,
            message,
        } => WitActrError::DependencyNotFound(wit2::DependencyNotFoundPayload {
            service_name,
            message,
        }),
        ActrError::DecodeFailure(message) => WitActrError::DecodeFailure(message),
        ActrError::NotImplemented(message) => WitActrError::NotImplemented(message),
        ActrError::Internal(message) => WitActrError::Internal(message),
        ActrError::DeliveryUncertain {
            operation_id,
            cause,
        } => WitActrError::DeliveryUncertain(wit2::DeliveryUncertainPayload {
            operation_id,
            cause,
        }),
        // `ActrError` is `#[non_exhaustive]`: unmapped future variants map
        // to the generic Internal wire variant so they survive the WIT
        // boundary rather than being lost.
        other => WitActrError::Internal(format!("unmapped actr error: {other}")),
    }
}

fn wit_actr_error_to_proto(e: WitActrError) -> ActrError {
    match e {
        WitActrError::Unavailable(msg) => ActrError::Unavailable(msg),
        WitActrError::ConnectionNotReady(info) => {
            ActrError::ConnectionNotReady(wit_connection_not_ready_info_to_proto(info))
        }
        WitActrError::TimedOut => ActrError::TimedOut,
        WitActrError::NotFound(msg) => ActrError::NotFound(msg),
        WitActrError::PermissionDenied(msg) => ActrError::PermissionDenied(msg),
        WitActrError::InvalidArgument(msg) => ActrError::InvalidArgument(msg),
        WitActrError::UnknownRoute(msg) => ActrError::UnknownRoute(msg),
        WitActrError::DependencyNotFound(p) => ActrError::DependencyNotFound {
            service_name: p.service_name,
            message: p.message,
        },
        WitActrError::DecodeFailure(msg) => ActrError::DecodeFailure(msg),
        WitActrError::NotImplemented(msg) => ActrError::NotImplemented(msg),
        WitActrError::Internal(msg) => ActrError::Internal(msg),
        WitActrError::DeliveryUncertain(p) => ActrError::DeliveryUncertain {
            operation_id: p.operation_id,
            cause: p.cause,
        },
    }
}

fn rpc_envelope_to_wit(envelope: &RpcEnvelope) -> WitRpcEnvelope {
    WitRpcEnvelope {
        request_id: envelope.request_id.clone(),
        route_key: envelope.route_key.clone(),
        payload: envelope
            .payload
            .as_ref()
            .map(|b| b.to_vec())
            .unwrap_or_default(),
        timeout_ms: envelope.timeout_ms,
    }
}

fn invocation_ctx_to_wit(
    ctx: &InvocationContext,
    ctx_token: u64,
    expects_response: bool,
    reply_enabled: bool,
) -> WitInvocationCtx {
    WitInvocationCtx {
        ctx_token,
        self_id: proto_actr_id_to_wit(&ctx.self_id),
        caller_id: ctx.caller_id.as_ref().map(proto_actr_id_to_wit),
        request_id: ctx.request_id.clone(),
        expects_response,
        reply_enabled,
    }
}

fn proto_data_chunk_to_wit(chunk: DataChunk) -> WitDataChunk {
    WitDataChunk {
        stream_id: chunk.stream_id,
        sequence: chunk.sequence,
        payload: chunk.payload.to_vec(),
        metadata: chunk
            .metadata
            .into_iter()
            .map(|entry| wit2::MetadataEntry {
                key: entry.key,
                value: entry.value,
            })
            .collect(),
        timestamp_ms: chunk.timestamp_ms,
    }
}

fn proto_peer_event_to_wit(event: PeerEvent) -> WitPeerEvent {
    WitPeerEvent {
        peer: proto_actr_id_to_wit(&event.peer),
        relayed: event.relayed,
        status: event.status.map(proto_webrtc_peer_status_to_wit),
    }
}

fn proto_webrtc_peer_status_to_wit(status: WebRtcPeerStatus) -> WitWebrtcPeerStatus {
    match status {
        WebRtcPeerStatus::Idle => WitWebrtcPeerStatus::Idle,
        WebRtcPeerStatus::Connecting => WitWebrtcPeerStatus::Connecting,
        WebRtcPeerStatus::Connected => WitWebrtcPeerStatus::Connected,
        WebRtcPeerStatus::Recovering => WitWebrtcPeerStatus::Recovering,
    }
}

fn proto_webrtc_network_path_to_wit(path: WebRtcNetworkPath) -> WitWebrtcNetworkPath {
    match path {
        WebRtcNetworkPath::Unknown => WitWebrtcNetworkPath::Unknown,
        WebRtcNetworkPath::Direct => WitWebrtcNetworkPath::Direct,
        WebRtcNetworkPath::Relayed => WitWebrtcNetworkPath::Relayed,
    }
}

fn proto_webrtc_unavailable_reason_to_wit(
    reason: WebRtcUnavailableReason,
) -> WitWebrtcUnavailableReason {
    match reason {
        WebRtcUnavailableReason::ConnectionNotReady => {
            WitWebrtcUnavailableReason::ConnectionNotReady
        }
        WebRtcUnavailableReason::PeerConnectionBuildFailed => {
            WitWebrtcUnavailableReason::PeerConnectionBuildFailed
        }
        WebRtcUnavailableReason::NegotiationFailed => WitWebrtcUnavailableReason::NegotiationFailed,
        WebRtcUnavailableReason::IceRestartFailed => WitWebrtcUnavailableReason::IceRestartFailed,
        WebRtcUnavailableReason::PeerConnectionRebuildFailed => {
            WitWebrtcUnavailableReason::PeerConnectionRebuildFailed
        }
        WebRtcUnavailableReason::UnsupportedRtcCapability => {
            WitWebrtcUnavailableReason::UnsupportedRtcCapability
        }
        WebRtcUnavailableReason::RtcResourceLimitExceeded => {
            WitWebrtcUnavailableReason::RtcResourceLimitExceeded
        }
        // WIT v2 predates the native PeerUnavailable reason. Project it as a
        // closed endpoint; discovery/reselection remains business-owned.
        WebRtcUnavailableReason::PeerUnavailable => WitWebrtcUnavailableReason::Closed,
        WebRtcUnavailableReason::RecoveryExhausted => WitWebrtcUnavailableReason::RecoveryExhausted,
        WebRtcUnavailableReason::Closed => WitWebrtcUnavailableReason::Closed,
        // Non_exhaustive source enum: an unknown reason still needs a WIT
        // projection; use the generic capability bucket.
        _ => WitWebrtcUnavailableReason::UnsupportedRtcCapability,
    }
}

fn proto_webrtc_peer_state_to_wit(state: WebRtcPeerState) -> WitWebrtcPeerState {
    WitWebrtcPeerState {
        peer: proto_actr_id_to_wit(&state.peer),
        pc_generation: state.pc_generation,
        revision: state.revision,
        status: proto_webrtc_peer_status_to_wit(state.status),
        sendable: state.sendable,
        network_path: proto_webrtc_network_path_to_wit(state.network_path),
        relayed: state.relayed,
        unavailable_reason: state
            .unavailable_reason
            .map(proto_webrtc_unavailable_reason_to_wit),
    }
}

fn system_time_to_wit(time: std::time::SystemTime) -> wit2::Timestamp {
    let duration = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    wit2::Timestamp {
        seconds: duration.as_secs(),
        nanoseconds: duration.subsec_nanos(),
    }
}

fn proto_credential_event_to_wit(event: CredentialEvent) -> WitCredentialEvent {
    WitCredentialEvent {
        new_expiry: system_time_to_wit(event.new_expiry),
    }
}

fn proto_backpressure_event_to_wit(event: BackpressureEvent) -> WitBackpressureEvent {
    WitBackpressureEvent {
        queue_len: event.queue_len as u64,
        threshold: event.threshold as u64,
    }
}

fn wit_data_chunk_to_proto(chunk: WitDataChunk) -> DataChunk {
    DataChunk {
        stream_id: chunk.stream_id,
        sequence: chunk.sequence,
        payload: chunk.payload.into(),
        metadata: chunk
            .metadata
            .into_iter()
            .map(|entry| MetadataEntry {
                key: entry.key,
                value: entry.value,
            })
            .collect(),
        timestamp_ms: chunk.timestamp_ms,
    }
}

fn wit_payload_type_to_proto(payload_type: WitPayloadType) -> PayloadType {
    match payload_type {
        WitPayloadType::RpcReliable => PayloadType::RpcReliable,
        WitPayloadType::RpcSignal => PayloadType::RpcSignal,
        WitPayloadType::StreamReliable => PayloadType::StreamReliable,
        WitPayloadType::StreamLatencyFirst => PayloadType::StreamLatencyFirst,
        WitPayloadType::MediaRtp => PayloadType::MediaRtp,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Instantiation
// ─────────────────────────────────────────────────────────────────────────────

// WASI filesystem operations use the ambient Tokio blocking pool. A separate
// runtime keeps a stalled guest operation away from the caller's blocking pool.
// A started filesystem operation cannot be canceled; four stalled operations
// can exhaust this pool until the underlying I/O returns.
fn wasi_guest_runtime() -> WasmResult<Handle> {
    static RUNTIME: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(4)
                .thread_name("actr-wasi-guest")
                .enable_all()
                .build()
        })
        .as_ref()
        .map(|runtime| runtime.handle().clone())
        .map_err(|error| {
            WasmError::LoadFailed(format!("cannot initialize WASI guest runtime: {error}"))
        })
}

// Enter only while polling: holding an EnterGuard across an await would leak
// the runtime context into unrelated tasks on the caller's executor.
pub(super) async fn with_wasi_runtime<F: std::future::Future>(
    runtime: Option<Handle>,
    future: F,
) -> F::Output {
    let mut future = std::pin::pin!(future);
    poll_fn(|cx| {
        let _guard = runtime.as_ref().map(Handle::enter);
        future.as_mut().poll(cx)
    })
    .await
}

// A stalled host filesystem must not consume the quota for creating or rebuilding Stores.
const MAX_CONCURRENT_WASI_PREOPENS: usize = 4;
static WASI_PREOPEN_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_WASI_PREOPENS);
const WASI_PREOPEN_QUOTA: &str = "concurrent WASI data directory opens";

fn wasi_preopen_workers() -> WasmResult<&'static Handle> {
    // The runtime owns only a blocking pool. Deadlines remain on the caller's
    // runtime, whose blocking workers must stay available for compilation.
    static WORKERS: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    WORKERS
        .get_or_init(|| {
            Builder::new_current_thread()
                .max_blocking_threads(MAX_CONCURRENT_WASI_PREOPENS)
                .thread_name("actr-wasi-preopen")
                .build()
        })
        .as_ref()
        .map(Runtime::handle)
        .map_err(|error| {
            WasmError::LoadFailed(format!("cannot initialize WASI preopen workers: {error}"))
        })
}

// Cancelling a queued blocking task does not immediately drop its captures.
// Keep the reservation outside the task until the worker claims it.
struct CancelQueuedOpen {
    abort: tokio::task::AbortHandle,
    permit: Arc<Mutex<Option<SemaphorePermit<'static>>>>,
}

impl Drop for CancelQueuedOpen {
    fn drop(&mut self) {
        self.permit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        self.abort.abort();
    }
}

async fn run_wasi_preopen(
    workers: &Handle,
    slots: &'static Semaphore,
    deadline: tokio::time::Instant,
    timeout: Duration,
    open: impl FnOnce() -> WasmResult<WasiFilesystemCtx> + Send + 'static,
) -> WasmResult<WasiFilesystemCtx> {
    let permit = slots
        .try_acquire()
        .map_err(|_| WasmError::ResourceLimitExceeded(WASI_PREOPEN_QUOTA))?;
    let reservation = Arc::new(Mutex::new(Some(permit)));
    let worker_reservation = Arc::clone(&reservation);
    let task = workers.spawn_blocking(move || {
        let _permit = worker_reservation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .ok_or_else(|| WasmError::LoadFailed("WASI directory open cancelled".into()))?;
        open()
    });
    let _cancel = CancelQueuedOpen {
        abort: task.abort_handle(),
        permit: reservation,
    };
    match crate::timer::timeout_at(crate::timer::ids::WASM_INSTANTIATION, deadline, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(WasmError::LoadFailed(format!(
            "WASI directory open task failed: {error}"
        ))),
        Err(_) => {
            record_timeout();
            Err(WasmError::InvocationTimeout(timeout))
        }
    }
}

/// Build a fresh async-world [`Store`] + component instance. Registers WASI
/// p2 and the Accessor-based `actr:workload/host` (0.6.0) linker imports.
async fn instantiate_parts_v2(
    engine: &Engine,
    component: &Component,
    limits: &WasmRuntimeLimits,
    filesystem: &WasiFilesystemCtx,
    deadline: tokio::time::Instant,
    wasi_runtime: Option<Handle>,
    egress: Option<Arc<crate::egress::EgressBroker>>,
) -> WasmResult<(Store<HostState>, ActrWorkloadGuestV2)> {
    let mut linker: Linker<HostState> = Linker::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(|e| {
        WasmError::LoadFailed(format!("failed to register WASI p2 linker imports: {e}"))
    })?;
    // D = HostState (impls HasData + HostWithStore + Host); host_getter is identity.
    super::component_bindings_v2::actr::workload::host::add_to_linker::<HostState, HostState>(
        &mut linker,
        |s| s,
    )
    .map_err(|e| {
        WasmError::LoadFailed(format!(
            "failed to register actr:workload/host@0.6.0 linker imports: {e}"
        ))
    })?;

    let mut state = HostState::new(limits);
    state.set_wasi_runtime_isolation(wasi_runtime.is_some());
    state.install_egress(egress);
    let scoped = state.egress.is_some();
    state.set_wasi_filesystem(filesystem.clone());
    let mut store = Store::new(engine, state);
    // issue #346: install the per-store limiter and initial fuel/epoch budget.
    store.limiter(|s| &mut s.limits);
    store
        .fuel_async_yield_interval(limits.fuel_async_yield_interval)
        .map_err(|e| WasmError::LoadFailed(format!("set fuel_async_yield_interval: {e}")))?;
    store
        .set_fuel(limits.fuel_per_invocation)
        .map_err(|e| WasmError::LoadFailed(format!("set fuel: {e}")))?;
    store.set_epoch_deadline(epoch_deadline_ticks(limits));
    let bindings = match crate::timer::timeout_at(
        crate::timer::ids::WASM_INSTANTIATION,
        deadline,
        with_wasi_runtime(
            wasi_runtime,
            ActrWorkloadGuestV2::instantiate_async(&mut store, component, &linker),
        ),
    )
    .await
    {
        Ok(Ok(bindings)) => bindings,
        Ok(Err(error)) => {
            record_instantiate_failure();
            if scoped {
                return Err(WasmError::LoadFailed(
                    "scoped Component instantiation failed".into(),
                ));
            }
            return Err(WasmError::LoadFailed(format!(
                "Component instantiate_async (v2) failed: {error:#}"
            )));
        }
        Err(_) => {
            record_instantiate_failure();
            record_timeout();
            return Err(WasmError::InvocationTimeout(limits.invocation_timeout));
        }
    };
    Ok((store, bindings))
}

// ─────────────────────────────────────────────────────────────────────────────
// WasmWorkloadV2
// ─────────────────────────────────────────────────────────────────────────────

/// Single 0.6.0 async-world wasm actr instance.
///
/// Owns the engine/component/store lifecycle (plus poison/rebuild); every
/// guest entry runs inside a single-task `Store::run_concurrent` region. The
/// per-invocation `ctx-token` is
/// allocated into [`HostState`]'s invocation table just before the region
/// opens and retired after it closes; a trap clears the whole table.
pub(crate) struct WasmWorkloadV2 {
    engine: Engine,
    component: Component,
    /// issue #346: resource limits retained for post-trap rebuild + per-entry
    /// fuel/epoch re-seed.
    limits: WasmRuntimeLimits,
    store: Option<Store<HostState>>,
    wasi_filesystem: WasiFilesystemCtx,
    egress: Option<Arc<crate::egress::EgressBroker>>,
    wasi_runtime: Option<Handle>,
    bindings: ActrWorkloadGuestV2,
    _epoch_ticker: Arc<EpochTicker>,
    _store_permit: StorePermit,
    /// Whether the component imports the v0.6 host reply boundary. Components
    /// without that import are legacy RETURN-style V2 guests whose dispatch
    /// bytes must continue through the normal pump return path.
    uses_explicit_reply_boundary: bool,
    poisoned: bool,
    rebuilds: u64,
    serial_wait_since: Option<tokio::time::Instant>,
}

impl std::fmt::Debug for WasmWorkloadV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmWorkloadV2")
            .field("poisoned", &self.poisoned)
            .field("rebuilds", &self.rebuilds)
            .finish_non_exhaustive()
    }
}

impl WasmWorkloadV2 {
    /// Build a V2 instance from an already-compiled engine/component pair.
    pub(crate) async fn instantiate(
        engine: &Engine,
        component: &Component,
        limits: &WasmRuntimeLimits,
        epoch_ticker: Arc<EpochTicker>,
        uses_explicit_reply_boundary: bool,
        wasi_data: Option<WasiDataGrant<'_>>,
        egress: Option<Arc<crate::egress::EgressBroker>>,
    ) -> WasmResult<Self> {
        let timeout = limits.invocation_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        let wasi_filesystem = if let Some(WasiDataGrant { directory, access }) = wasi_data {
            let directory = directory.to_path_buf();
            let capability = match access {
                WasiDataAccess::ReadOnly => WASI_DATA_READ_ONLY,
                WasiDataAccess::ReadWrite => WASI_DATA_READ_WRITE,
            };
            run_wasi_preopen(
                wasi_preopen_workers()?,
                &WASI_PREOPEN_SLOTS,
                deadline,
                timeout,
                move || {
                    HostState::preopen_data_dir(&directory, access).map_err(|error| {
                        WasmError::LoadFailed(format!(
                            "cannot grant required capability `{capability}` from the configured WASI data directory: {error}"
                        ))
                    })
                },
            )
            .await?
        } else {
            WasiFilesystemCtx::default()
        };
        if tokio::time::Instant::now() >= deadline {
            record_timeout();
            return Err(WasmError::InvocationTimeout(timeout));
        }
        let wasi_runtime = wasi_data.map(|_| wasi_guest_runtime()).transpose()?;
        let store_permit = acquire_store(limits)?;
        let _instantiate_permit = acquire_instantiate(limits)?;
        let (store, bindings) = instantiate_parts_v2(
            engine,
            component,
            limits,
            &wasi_filesystem,
            deadline,
            wasi_runtime.clone(),
            egress.clone(),
        )
        .await?;
        tracing::info!("wasm Component instantiated (v2 async world)");
        Ok(Self {
            engine: engine.clone(),
            component: component.clone(),
            limits: *limits,
            store: Some(store),
            wasi_filesystem,
            egress,
            wasi_runtime,
            bindings,
            _epoch_ticker: epoch_ticker,
            _store_permit: store_permit,
            uses_explicit_reply_boundary,
            poisoned: false,
            rebuilds: 0,
            serial_wait_since: None,
        })
    }

    /// Compatibility init entry for the loader's shared `InitPayloadV1`.
    /// Component-model lifecycle initialization itself is handled by exports.
    pub(crate) fn init(&mut self, init_payload: &guest_abi::InitPayloadV1) -> WasmResult<()> {
        tracing::debug!(
            actr_type = %init_payload.actr_type,
            realm = %init_payload.realm,
            "wasm Component workload init (v2; Component-model lifecycle handles this implicitly)"
        );
        Ok(())
    }

    #[cfg(feature = "test-utils")]
    pub(crate) fn rebuild_count(&self) -> u64 {
        self.rebuilds
    }

    /// Whether this guest opted into the v0.6 explicit host reply boundary.
    /// Components that omit the host import continue returning dispatch bytes
    /// directly (for example the C and Go V2 guests).
    pub(crate) fn uses_explicit_reply_boundary(&self) -> bool {
        self.uses_explicit_reply_boundary
    }

    /// issue #346: re-seed per-entry fuel + epoch deadline. Call before every
    /// guest entry so a runaway compute loop is preempted (fuel check points)
    /// and the epoch backstop is armed.
    fn reseed_fuel(&mut self) -> WasmResult<()> {
        self.store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .set_fuel(self.limits.fuel_per_invocation)
            .map_err(|e| WasmError::ExecutionFailed(format!("set fuel: {e}")))?;
        self.store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .set_epoch_deadline(epoch_deadline_ticks(&self.limits));
        Ok(())
    }

    /// Rebuild a poisoned store (fresh Store + re-instantiate), discarding
    /// the guest's in-memory state. No-op if not poisoned.
    async fn ensure_instance(&mut self) -> WasmResult<()> {
        if !self.poisoned {
            return Ok(());
        }
        tracing::warn!(
            rebuild_attempt = self.rebuilds + 1,
            "rebuilding poisoned wasm store (v2) after a prior guest trap; \
             guest in-memory state is discarded (lifecycle/queue not replayed)"
        );
        // Keep the poisoned Store intact when quota denial must be retried.
        let _instantiate_permit = acquire_instantiate(&self.limits)?;
        let deadline = tokio::time::Instant::now() + self.limits.invocation_timeout;
        drop(self.store.take());
        match instantiate_parts_v2(
            &self.engine,
            &self.component,
            &self.limits,
            &self.wasi_filesystem,
            deadline,
            self.wasi_runtime.clone(),
            self.egress.clone(),
        )
        .await
        {
            Ok((store, bindings)) => {
                self.store = Some(store);
                self.bindings = bindings;
                self.poisoned = false;
                self.rebuilds += 1;
                tracing::info!(
                    rebuilds = self.rebuilds,
                    "wasm store rebuilt (v2); serviceable"
                );
                Ok(())
            }
            Err(e @ WasmError::ResourceLimitExceeded(_)) => Err(e),
            Err(e) => Err(WasmError::LoadFailed(format!(
                "failed to rebuild poisoned wasm store (v2): {e}"
            ))),
        }
    }

    /// Mark the store poisoned after a trap and clear the whole invocation
    /// table (every in-flight token is dead). Returns a distinct
    /// [`WasmError::InstanceTrapped`].
    fn trap_poison(&mut self, entry: &str, trap: wasmtime::Error) -> WasmError {
        // Wasmtime does not promise that dropping an individual concurrent
        // call cancels its guest task. The physical Store is the fault and
        // cancellation boundary, so never retain it after a trap.
        self.discard_store();
        if self.egress.is_some() {
            tracing::error!(entry, "scoped wasm guest trapped; store discarded");
            return match super::error::classify_trap(entry, trap) {
                WasmError::InstanceTrapped(_) => {
                    WasmError::InstanceTrapped("scoped guest trapped".into())
                }
                error => error,
            };
        }
        tracing::error!(entry, error = %trap, "wasm guest trapped; store discarded");
        super::error::classify_trap(entry, trap)
    }

    fn timeout_poison(&mut self) -> WasmError {
        self.discard_store();
        record_timeout();
        WasmError::InvocationTimeout(self.limits.invocation_timeout)
    }

    /// Handle one inbound RPC request through the async world.
    #[allow(dead_code)]
    pub(crate) async fn handle(
        &mut self,
        request_bytes: &[u8],
        ctx: InvocationContext,
        host_abi: &HostAbiFn,
    ) -> WasmResult<Vec<u8>> {
        self.handle_with_reply(request_bytes, ctx, host_abi, None, true, None, None, None)
            .await
    }

    pub(crate) fn egress_broker(&self) -> Option<&Arc<crate::egress::EgressBroker>> {
        self.egress.as_ref()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_with_reply(
        &mut self,
        request_bytes: &[u8],
        ctx: InvocationContext,
        host_abi: &HostAbiFn,
        reply_deliver: Option<Arc<dyn actr_framework::Deliver>>,
        expects_response: bool,
        reply_claimed: Option<Arc<std::sync::atomic::AtomicBool>>,
        reply_deadline: Option<tokio::time::Instant>,
        scope: Option<Arc<RequestScope>>,
    ) -> WasmResult<Vec<u8>> {
        if scope.as_ref().is_some_and(|scope| !scope.is_active()) {
            return Err(WasmError::RequestScopeEnded);
        }
        self.ensure_instance().await?;

        let envelope = RpcEnvelope::decode(request_bytes).map_err(|e| {
            WasmError::ExecutionFailed(format!(
                "host failed to decode RpcEnvelope before dispatch: {e}"
            ))
        })?;
        if let Some(broker) = &self.egress {
            broker
                .authorize_inbound(&ctx, &envelope.route_key)
                .map_err(WasmError::DispatchFailed)?;
        }
        if scope.as_ref().is_some_and(|scope| !scope.is_active()) {
            return Err(WasmError::RequestScopeEnded);
        }
        // #251 request-path diagnostics: record that the envelope crossed
        // from the host into the guest. Info-level so the default
        // RUST_LOG=info of the polyglot e2e captures it in server.log.
        tracing::info!(
            target: "actr_wasm_dispatch",
            request_id = %envelope.request_id,
            route_key = %envelope.route_key,
            payload_type = "RpcReliable",
            direction = ?envelope.direction.and_then(|raw| Direction::try_from(raw).ok()),
            payload_len = envelope.payload.as_ref().map_or(0, |p| p.len()),
            source_actr = ?ctx.caller_id,
            target_actr = %ctx.self_id,
            "wasm host dispatch entered: RpcEnvelope delivered into wasm guest (serial path)"
        );
        let wit_envelope = rpc_envelope_to_wit(&envelope);
        let _invocation_permit = acquire_invocation(&self.limits)?;
        self.reseed_fuel()?;
        let reply_enabled = reply_deliver.is_some();
        // Register this invocation and thread its token into the guest.
        let token = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .data_mut()
            .alloc_invocation_with_reply(
                ctx.clone(),
                host_abi.clone(),
                reply_deliver,
                expects_response,
                reply_claimed,
                reply_deadline,
                scope.clone(),
            );
        let active_egress = self
            .store
            .as_ref()
            .expect("serviceable wasm instance must have a Store")
            .data()
            .invocation_active_egress(token);
        let uncertain_egress = self
            .store
            .as_ref()
            .expect("serviceable wasm instance must have a Store")
            .data()
            .invocation_uncertain_egress(token);
        let cancelled_egress = self
            .store
            .as_ref()
            .expect("serviceable wasm instance must have a Store")
            .data()
            .invocation_cancelled_egress(token);
        let inv = invocation_ctx_to_wit(&ctx, token, expects_response, reply_enabled);
        let wasi_runtime = self.wasi_runtime.clone();
        let caller_runtime = wasi_runtime.as_ref().map(|_| Handle::current());
        let bindings = &self.bindings;
        let invocation_deadline = tokio::time::Instant::now() + self.limits.invocation_timeout;
        let deadline = scope.as_ref().map_or(invocation_deadline, |scope| {
            invocation_deadline.min(scope.deadline())
        });
        let region_scope = scope.clone();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guest_started = started.clone();
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let region_entered = entered.clone();
        let region = {
            let store = self
                .store
                .as_mut()
                .expect("serviceable wasm instance must have a Store");
            if scope.is_some() {
                yield_at_each_epoch(&mut store.as_context_mut());
            }
            let region = store.run_concurrent(async move |accessor| {
                region_entered.store(true, std::sync::atomic::Ordering::Relaxed);
                run_serial_export(accessor, token, true, async {
                    let scope_ended = {
                        let _guard = caller_runtime.as_ref().map(Handle::enter);
                        region_scope
                            .as_ref()
                            .is_some_and(|scope| !scope.is_active())
                    };
                    if scope_ended {
                        return Ok(Err(WitActrError::TimedOut));
                    }
                    let call = bindings.actr_workload_workload().call_dispatch(
                        accessor,
                        wit_envelope,
                        inv,
                    );
                    let mut call = std::pin::pin!(call);
                    poll_fn(|cx| {
                        guest_started.store(true, std::sync::atomic::Ordering::Relaxed);
                        call.as_mut().poll(cx)
                    })
                    .await
                })
                .await
            });
            let mut region = std::pin::pin!(with_wasi_runtime(wasi_runtime, region));
            let poll_region = poll_fn(|cx| {
                if tokio::time::Instant::now() >= deadline {
                    return Poll::Ready(None);
                }
                region.as_mut().poll(cx).map(Some)
            });
            tokio::select! {
                biased;
                _ = RequestScope::wait_cancelled(scope.as_deref()) => None,
                _ = crate::timer::sleep_until(crate::timer::ids::WASM_GUEST_INVOCATION, deadline) => None,
                result = poll_region => result,
            }
        };
        let uncertain = || {
            active_egress
                .as_ref()
                .and_then(|active| {
                    active
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .find_map(|id| id.get().cloned())
                })
                .or_else(|| {
                    cancelled_egress.as_ref().and_then(|cancelled| {
                        cancelled
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .iter()
                            .next()
                            .cloned()
                    })
                })
                .or_else(|| {
                    uncertain_egress.as_ref().and_then(|known| {
                        known
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .iter()
                            .next()
                            .cloned()
                    })
                })
                .map(|operation_id| {
                    WasmError::DispatchFailed(ActrError::DeliveryUncertain {
                        operation_id,
                        cause: "WASM invocation ended with uncertain egress delivery".into(),
                    })
                })
        };
        if scope.as_ref().is_some_and(|scope| !scope.is_active()) {
            let error = uncertain();
            let discard = started.load(std::sync::atomic::Ordering::Relaxed)
                || (self.egress.is_some()
                    && entered.load(std::sync::atomic::Ordering::Relaxed)
                    && tokio::time::Instant::now().saturating_duration_since(
                        *self
                            .serial_wait_since
                            .get_or_insert(invocation_deadline - self.limits.invocation_timeout),
                    ) >= self.limits.invocation_timeout);
            if discard {
                self.discard_store();
            } else if let Some(store) = self.store.as_mut() {
                store.epoch_deadline_trap();
                store.data_mut().remove_invocation(token);
            }
            record_timeout();
            return Err(error.unwrap_or(WasmError::RequestScopeEnded));
        }
        let Some(region) = region else {
            let error = uncertain();
            let timeout = self.timeout_poison();
            return Err(error.unwrap_or(timeout));
        };
        self.serial_wait_since = None;
        let pending_egress = active_egress
            .as_ref()
            .is_some_and(|active| !active.lock().unwrap_or_else(|e| e.into_inner()).is_empty())
            || cancelled_egress.as_ref().is_some_and(|cancelled| {
                !cancelled
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
            });
        if pending_egress {
            let error = uncertain();
            self.discard_store();
            return Err(error.unwrap_or_else(|| {
                WasmError::ExecutionFailed("scoped guest returned while egress was pending".into())
            }));
        }

        // Region closed: retire the token unless the guest returned the
        // explicit-boundary marker. A generated EXPLICIT handler may move its
        // Reply handle into a later task; the host import retires that token
        // when the later reply is accepted.
        let dispatch_succeeded = matches!(&region, Ok(Ok(Ok(_))));
        let returned_deferred = matches!(
            &region,
            Ok(Ok(Ok(bytes))) if bytes.as_slice() == DEFERRED_REPLY_SENTINEL
        );
        let (reply_completed, reply_claimed, fallback_deliver) = if !self.poisoned {
            let store = self
                .store
                .as_mut()
                .expect("serviceable wasm instance must have a Store");
            if scope.is_some() {
                store.epoch_deadline_trap();
            }
            let state = store.data_mut();
            if dispatch_succeeded {
                state.flush_pending_reply(token);
            }
            if returned_deferred {
                state.claim_invocation_reply(token);
            }
            let reply_completed = state.invocation_reply_completed(token);
            let reply_claimed = state.invocation_reply_claimed(token);
            let fallback_deliver = state.unclaimed_reply_deliver(token);
            // Only a successful dispatch may defer its reply.  A guest error
            // is returned to the pump immediately, which completes the
            // ReplyDeliver there; retaining its token until the TTL would
            // leave stale invocation state after every failed request.
            let retain_for_reply =
                dispatch_succeeded && reply_enabled && !reply_completed && reply_claimed;
            state.finish_invocation(token, retain_for_reply);
            (reply_completed, reply_claimed, fallback_deliver)
        } else {
            (false, false, None)
        };

        match region {
            // Region-level failure (trap surfaced out of run_concurrent).
            Err(trap) => {
                tracing::error!(
                    target: "actr_wasm_dispatch",
                    request_id = %envelope.request_id,
                    route_key = %envelope.route_key,
                    "wasm dispatch failed: guest region trapped before completing"
                );
                let uncertain = uncertain();
                let failure = self.trap_poison("dispatch", trap);
                Err(uncertain.unwrap_or(failure))
            }
            Ok(call) => match call {
                Ok(Ok(bytes)) => {
                    let fallback_delivered = !reply_completed
                        && !reply_claimed
                        && fallback_deliver.is_some_and(|deliver| {
                            deliver.deliver(actr_framework::ReplyOutcome {
                                request_id: ctx.request_id.clone(),
                                result: Ok(Bytes::from(bytes.clone())),
                                emit_response: expects_response,
                            });
                            true
                        });
                    let bytes = if reply_completed || reply_claimed || fallback_delivered {
                        Vec::new()
                    } else {
                        bytes
                    };
                    tracing::info!(
                        target: "actr_wasm_dispatch",
                        request_id = %envelope.request_id,
                        route_key = %envelope.route_key,
                        response_len = bytes.len(),
                        "wasm dispatch completed: guest response returned to host (serial path)"
                    );
                    Ok(bytes)
                }
                Ok(Err(wit_err)) => {
                    let error = wit_actr_error_to_proto(wit_err);
                    if self.egress.is_some() {
                        if let ActrError::DeliveryUncertain { operation_id, .. } = &error
                            && uncertain_egress.as_ref().is_some_and(|known| {
                                known
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .contains(operation_id)
                            })
                        {
                            return Err(WasmError::DispatchFailed(ActrError::DeliveryUncertain {
                                operation_id: operation_id.clone(),
                                cause: "scoped egress delivery is uncertain".into(),
                            }));
                        }
                        return Err(WasmError::ExecutionFailed(
                            "scoped guest dispatch returned an error".into(),
                        ));
                    }
                    tracing::error!(
                        target: "actr_wasm_dispatch",
                        request_id = %envelope.request_id,
                        route_key = %envelope.route_key,
                        error = %error,
                        "wasm dispatch failed: guest dispatch returned error"
                    );
                    if matches!(error, ActrError::DeliveryUncertain { .. }) {
                        Err(WasmError::DispatchFailed(error))
                    } else {
                        Err(WasmError::ExecutionFailed(format!(
                            "guest dispatch returned error: {error:?}"
                        )))
                    }
                }
                Err(trap) => {
                    tracing::error!(
                        target: "actr_wasm_dispatch",
                        request_id = %envelope.request_id,
                        route_key = %envelope.route_key,
                        "wasm dispatch failed: guest call trapped"
                    );
                    let uncertain = uncertain();
                    let failure = self.trap_poison("dispatch", trap);
                    Err(uncertain.unwrap_or(failure))
                }
            },
        }
    }

    pub(crate) async fn call_on_start(
        &mut self,
        ctx: InvocationContext,
        host_abi: &HostAbiFn,
    ) -> WasmResult<()> {
        self.ensure_instance().await?;
        let _invocation_permit = acquire_invocation(&self.limits)?;
        // Arm the Store before installing invocation state so every early
        // error path leaves the per-call table empty.
        self.reseed_fuel()?;
        let token = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .data_mut()
            .alloc_invocation(ctx.clone(), host_abi.clone());
        let inv = invocation_ctx_to_wit(&ctx, token, false, false);
        // issue #346: re-seed fuel + epoch deadline before the guest entry,
        // then bound the whole run_concurrent region with the wall-clock
        // timeout. fuel/epoch preempt non-yielding compute; the timeout bounds
        // a guest that awaits a host import indefinitely.
        let wasi_runtime = self.wasi_runtime.clone();
        let bindings = &self.bindings;
        let region_fut = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .run_concurrent(async move |accessor| {
                run_serial_export(
                    accessor,
                    token,
                    false,
                    bindings
                        .actr_workload_workload()
                        .call_on_start(accessor, inv),
                )
                .await
            });
        let region = match crate::timer::timeout(
            crate::timer::ids::WASM_GUEST_INVOCATION,
            self.limits.invocation_timeout,
            with_wasi_runtime(wasi_runtime, region_fut),
        )
        .await
        {
            Ok(region) => region,
            Err(_) => return Err(self.timeout_poison()),
        };
        self.finish_lifecycle("on_start", token, region)
    }

    pub(crate) async fn call_on_ready(
        &mut self,
        ctx: InvocationContext,
        host_abi: &HostAbiFn,
    ) -> WasmResult<()> {
        self.ensure_instance().await?;
        let _invocation_permit = acquire_invocation(&self.limits)?;
        self.reseed_fuel()?;
        let token = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .data_mut()
            .alloc_invocation(ctx.clone(), host_abi.clone());
        let inv = invocation_ctx_to_wit(&ctx, token, false, false);
        let wasi_runtime = self.wasi_runtime.clone();
        let bindings = &self.bindings;
        let region_fut = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .run_concurrent(async move |accessor| {
                run_serial_export(
                    accessor,
                    token,
                    false,
                    bindings
                        .actr_workload_workload()
                        .call_on_ready(accessor, inv),
                )
                .await
            });
        let region = match crate::timer::timeout(
            crate::timer::ids::WASM_GUEST_INVOCATION,
            self.limits.invocation_timeout,
            with_wasi_runtime(wasi_runtime, region_fut),
        )
        .await
        {
            Ok(region) => region,
            Err(_) => return Err(self.timeout_poison()),
        };
        self.finish_lifecycle("on_ready", token, region)
    }

    pub(crate) async fn call_on_stop(
        &mut self,
        ctx: InvocationContext,
        host_abi: &HostAbiFn,
    ) -> WasmResult<()> {
        self.ensure_instance().await?;
        let _invocation_permit = acquire_invocation(&self.limits)?;
        self.reseed_fuel()?;
        let token = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .data_mut()
            .alloc_invocation(ctx.clone(), host_abi.clone());
        let inv = invocation_ctx_to_wit(&ctx, token, false, false);
        let wasi_runtime = self.wasi_runtime.clone();
        let bindings = &self.bindings;
        let region_fut = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .run_concurrent(async move |accessor| {
                run_serial_export(
                    accessor,
                    token,
                    false,
                    bindings
                        .actr_workload_workload()
                        .call_on_stop(accessor, inv),
                )
                .await
            });
        let region = match crate::timer::timeout(
            crate::timer::ids::WASM_GUEST_INVOCATION,
            self.limits.invocation_timeout,
            with_wasi_runtime(wasi_runtime, region_fut),
        )
        .await
        {
            Ok(region) => region,
            Err(_) => return Err(self.timeout_poison()),
        };
        self.finish_lifecycle("on_stop", token, region)
    }

    /// Retire the token and classify a fallible-hook region outcome: outer
    /// `Err`/inner trap → poison+rebuild; inner business `Err` →
    /// `ExecutionFailed` (does NOT poison).
    fn finish_lifecycle(
        &mut self,
        label: &str,
        token: u64,
        region: wasmtime::Result<wasmtime::Result<Result<(), WitActrError>>>,
    ) -> WasmResult<()> {
        if !self.poisoned {
            self.store
                .as_mut()
                .expect("serviceable wasm instance must have a Store")
                .data_mut()
                .remove_invocation(token);
        }
        match region {
            Err(trap) => Err(self.trap_poison(label, trap)),
            Ok(call_result) => match call_result {
                Ok(inner) => inner.map_err(|e| {
                    if self.egress.is_some() {
                        return WasmError::ExecutionFailed(format!("scoped guest {label} failed"));
                    }
                    WasmError::ExecutionFailed(format!(
                        "{label} error: {:?}",
                        wit_actr_error_to_proto(e)
                    ))
                }),
                Err(trap) => Err(self.trap_poison(label, trap)),
            },
        }
    }

    /// Drive one DataChunk fast-path chunk.
    pub(crate) async fn handle_data_chunk(
        &mut self,
        chunk: DataChunk,
        sender: ActrId,
        ctx: InvocationContext,
        host_abi: &HostAbiFn,
    ) -> WasmResult<()> {
        self.ensure_instance().await?;
        let _invocation_permit = acquire_invocation(&self.limits)?;
        self.reseed_fuel()?;
        let stream_id = chunk.stream_id.clone();
        let wit_chunk = proto_data_chunk_to_wit(chunk);
        let wit_sender = proto_actr_id_to_wit(&sender);
        let (token, captured_token) = {
            let state = self
                .store
                .as_mut()
                .expect("serviceable wasm instance must have a Store")
                .data_mut();
            let token = state.alloc_invocation(ctx.clone(), host_abi.clone());
            let captured_token = state.begin_stream_callback(&stream_id, token);
            (token, captured_token)
        };
        let inv = invocation_ctx_to_wit(&ctx, token, false, false);

        let wasi_runtime = self.wasi_runtime.clone();
        let bindings = &self.bindings;
        let region_fut = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .run_concurrent(async move |accessor| {
                run_serial_export(
                    accessor,
                    token,
                    false,
                    bindings
                        .actr_workload_workload()
                        .call_on_data_chunk(accessor, wit_chunk, wit_sender, inv),
                )
                .await
            });
        let region = match crate::timer::timeout(
            crate::timer::ids::WASM_GUEST_INVOCATION,
            self.limits.invocation_timeout,
            with_wasi_runtime(wasi_runtime, region_fut),
        )
        .await
        {
            Ok(region) => region,
            Err(_) => return Err(self.timeout_poison()),
        };

        if !self.poisoned {
            let state = self
                .store
                .as_mut()
                .expect("serviceable wasm instance must have a Store")
                .data_mut();
            state.end_stream_callback(captured_token, token);
            state.remove_invocation(token);
        }

        match region {
            Err(trap) => Err(self.trap_poison("on_data_chunk", trap)),
            Ok(call) => match call {
                Ok(inner) => inner.map_err(|e| {
                    if self.egress.is_some() {
                        return WasmError::ExecutionFailed(
                            "scoped guest data callback failed".into(),
                        );
                    }
                    WasmError::ExecutionFailed(format!(
                        "on_data_chunk error: {:?}",
                        wit_actr_error_to_proto(e)
                    ))
                }),
                Err(trap) => Err(self.trap_poison("on_data_chunk", trap)),
            },
        }
    }

    /// Drive one infallible observation hook. The full invocation context is
    /// passed to the guest and its token is registered so the hook's own host
    /// imports (e.g. `ctx.call_raw`) resolve their `HostAbiFn`.
    pub(crate) async fn call_hook_event(
        &mut self,
        event: PackageHookEvent,
        ctx: InvocationContext,
        host_abi: &HostAbiFn,
    ) -> WasmResult<()> {
        self.ensure_instance().await?;
        let _invocation_permit = acquire_invocation(&self.limits)?;
        self.reseed_fuel()?;
        let label = event.request_id();
        let token = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .data_mut()
            .alloc_invocation(ctx.clone(), host_abi.clone());
        let inv = invocation_ctx_to_wit(&ctx, token, false, false);

        let wasi_runtime = self.wasi_runtime.clone();
        let bindings = &self.bindings;
        let region_fut = self
            .store
            .as_mut()
            .expect("serviceable wasm instance must have a Store")
            .run_concurrent(async move |accessor| {
                run_serial_export(
                    accessor,
                    token,
                    false,
                    run_hook_region(accessor, bindings, event, inv),
                )
                .await
            });
        let region = match crate::timer::timeout(
            crate::timer::ids::WASM_GUEST_INVOCATION,
            self.limits.invocation_timeout,
            with_wasi_runtime(wasi_runtime, region_fut),
        )
        .await
        {
            Ok(region) => region,
            Err(_) => return Err(self.timeout_poison()),
        };

        if !self.poisoned {
            self.store
                .as_mut()
                .expect("serviceable wasm instance must have a Store")
                .data_mut()
                .remove_invocation(token);
        }

        match region {
            Err(trap) => Err(self.trap_poison(label, trap)),
            Ok(inner) => inner.map_err(|trap| self.trap_poison(label, trap)),
        }
    }

    // ─────────────────────────────────────────────────────────────────────
    // M5 — open concurrency: the resident `run_concurrent` region runner
    // ─────────────────────────────────────────────────────────────────────

    /// Drive this instance as a **resident** `run_concurrent` region for the
    /// whole life of the runner task, so several distinct-conflict-key
    /// dispatches are genuinely in flight on the ONE wasm instance at once
    /// and interleave at their host-import `.await` points (the M0 spike's
    /// Mechanism-1 substrate).
    ///
    /// Ownership contract (kept transparent to [`crate::executor`]): `self` is
    /// consumed and moved into the runner task; `cmd_rx` is the *same* command
    /// channel the serial `run_loop` would own, carrying frozen [`ActrCmd`]s.
    /// A `Dispatch` is pushed into a `FuturesUnordered` inside the live region;
    /// every other command is a **barrier** (drain in-flight, run alone,
    /// resume), preserving lifecycle ordering and the single-runner invariant.
    ///
    /// # Concurrency width
    ///
    /// The runner sets **no** width cap and never inspects conflict keys: the
    /// upstream scheduler's budget `C` is the single source of truth for how
    /// many dispatches are ever in flight (it only re-arms a key after that
    /// key's reply resolves), so `FuturesUnordered` is naturally `≤ C` and
    /// same-key FIFO is enforced one layer up.
    ///
    /// # Fault isolation
    ///
    /// The reply ledger lives **outside** the region (`Arc<Mutex<..>>`, locked
    /// only for momentary insert/remove, never across an `.await`). A guest
    /// fault may collapse the entire region to an outer `Err` or surface from
    /// an individual generated call future. Either way the ledger is the only
    /// place the in-flight siblings' reply senders survive: the supervisor
    /// drains it, fails every pending reply with a retryable error, poisons +
    /// clears the invocation table, rebuilds a fresh store, and re-enters a new
    /// region with the *same* `cmd_rx` (the command queue is plain Rust data a
    /// trap cannot destroy).
    pub(crate) async fn run_interleaved(
        mut self,
        mut cmd_rx: mpsc::Receiver<ActrCmd>,
        dispatch_timeout: Option<Duration>,
    ) {
        // Region-external reply ledger (hard constraint): survives a region
        // trap so no caller is left hanging when the whole region collapses.
        let ledger: Arc<Mutex<HashMap<u64, PendingReply>>> = Arc::new(Mutex::new(HashMap::new()));
        let pending_barrier: Arc<Mutex<Option<ActrCmd>>> = Arc::new(Mutex::new(None));
        let (deadline_tx, mut deadline_rx) = mpsc::unbounded_channel();
        let mut region_generation = 0_u64;

        loop {
            // Rebuild a poisoned store before (re)entering the region.
            // Snapshot before the attempt so a release racing the denial
            // cannot be lost between `ensure_instance` and the wait below.
            let release_generation = quota_release_snapshot();
            if let Err(error) = self.ensure_instance().await {
                if matches!(error, WasmError::ResourceLimitExceeded(_)) {
                    tracing::warn!(
                        %error,
                        "v2 interleaved runner: rebuild quota busy; waiting for a release event"
                    );
                    wait_for_quota_release_after(release_generation).await;
                    continue;
                }
                tracing::error!(
                    %error,
                    "v2 interleaved runner: store rebuild failed; terminating runner \
                     and failing all pending replies"
                );
                let error =
                    ActrError::Unavailable("actr instance unrecoverable after trap".to_string());
                drain_and_fail(&ledger, error.clone());
                fail_pending_command(&pending_barrier, error);
                return;
            }

            if let Err(error) = self.reseed_fuel() {
                tracing::error!(%error, "v2 interleaved runner: failed to arm execution budget");
                let error = ActrError::Unavailable("actr execution budget unavailable".to_string());
                drain_and_fail(&ledger, error.clone());
                fail_pending_command(&pending_barrier, error);
                return;
            }

            let wasi_runtime = self.wasi_runtime.clone();
            let caller_runtime = wasi_runtime.as_ref().map(|_| Handle::current());
            let bindings = &self.bindings;
            let ledger_region = Arc::clone(&ledger);
            let pending_barrier_region = Arc::clone(&pending_barrier);
            let deadline_tx_region = deadline_tx.clone();
            let cmd_rx_ref = &mut cmd_rx;
            let limits = self.limits;
            region_generation = region_generation.wrapping_add(1);
            let generation = region_generation;

            let exit = {
                let region = self
                    .store
                    .as_mut()
                    .expect("serviceable wasm instance must have a Store")
                    .run_concurrent(async move |accessor| {
                        with_wasi_runtime(
                            caller_runtime,
                            resident_region(
                                accessor,
                                bindings,
                                cmd_rx_ref,
                                &ledger_region,
                                &pending_barrier_region,
                                &deadline_tx_region,
                                generation,
                                dispatch_timeout,
                                limits,
                            ),
                        )
                        .await
                    });
                let region = with_wasi_runtime(wasi_runtime, region);
                tokio::pin!(region);
                loop {
                    tokio::select! {
                        biased;
                        Some(expired) = deadline_rx.recv() => {
                            let live = expired.generation == generation && ledger
                                .lock()
                                .expect("reply ledger mutex poisoned")
                                .contains_key(&expired.token);
                            if live {
                                break ResidentRunExit::TimedOut(expired.token);
                            }
                        }
                        result = &mut region => break ResidentRunExit::Region(result),
                    }
                }
            };

            match exit {
                // Clean exit: `cmd_rx` closed or an explicit `Shutdown`. All
                // work drained and replied before we got here.
                ResidentRunExit::Region(Ok(RegionExit::Closed | RegionExit::Shutdown)) => return,
                ResidentRunExit::Region(Ok(RegionExit::CallerCanceled(token))) => {
                    self.fail_all_and_cancel(&ledger, token);
                }
                ResidentRunExit::Region(Ok(RegionExit::GuestCallFailed { token, error })) => {
                    self.fail_all_and_inner_error(&ledger, token, error);
                }
                ResidentRunExit::TimedOut(token)
                | ResidentRunExit::Region(Ok(RegionExit::RequestScopeEnded(token))) => {
                    self.fail_all_and_timeout(&ledger, token);
                }
                // A guest trap tore the whole region down. Fail every in-flight
                // sibling, poison, and loop to rebuild + re-enter.
                ResidentRunExit::Region(Err(trap)) => self.fail_all_and_poison(&ledger, trap),
            }
        }
    }

    pub(crate) fn sweep_expired_deferred_replies(&mut self, now: tokio::time::Instant) -> usize {
        let Some(store) = self.store.as_mut() else {
            return 0;
        };
        store
            .data_mut()
            .sweep_expired_deferred_replies(crate::lifecycle::dedup::INFLIGHT_TTL, now)
    }

    /// Trap recovery for the resident region: fail every still-pending reply in
    /// the region-external ledger (a trap is a whole-instance fault — siblings
    /// are collateral, not adjudicated individually), then poison + clear the
    /// invocation table so the next loop iteration rebuilds a fresh store.
    fn fail_all_and_poison(
        &mut self,
        ledger: &Arc<Mutex<HashMap<u64, PendingReply>>>,
        trap: wasmtime::Error,
    ) {
        let classified = super::error::classify_trap("interleaved region", trap);
        self.discard_store();
        let failed = drain_and_fail(ledger, ActrError::Unavailable(classified.to_string()));
        tracing::error!(
            error = %classified,
            failed_siblings = failed,
            rebuild_attempt = self.rebuilds + 1,
            "wasm guest trapped (v2 interleaved region); whole region collapsed, \
             all in-flight siblings failed with a retryable error; store poisoned, \
             rebuilding a fresh instance"
        );
    }

    fn fail_all_and_timeout(
        &mut self,
        ledger: &Arc<Mutex<HashMap<u64, PendingReply>>>,
        timed_out_token: u64,
    ) {
        // Dropping the whole Store is Wasmtime's hard cancellation boundary
        // for call_concurrent tasks. Do it before resolving any reply so the
        // scheduler cannot free a key while timed-out guest work still runs.
        self.discard_store();
        let timed_out = ledger
            .lock()
            .expect("reply ledger mutex poisoned")
            .remove(&timed_out_token);
        if let Some(pending) = timed_out {
            pending.fail(ActrError::TimedOut);
        }
        let failed = drain_and_fail(
            ledger,
            ActrError::Unavailable("actr instance timed out; message may be retried".to_string()),
        );
        record_timeout();
        tracing::error!(
            failed_siblings = failed,
            rebuild_attempt = self.rebuilds + 1,
            "wasm guest exceeded the resident-region security deadline; store poisoned"
        );
    }

    fn fail_all_and_inner_error(
        &mut self,
        ledger: &Arc<Mutex<HashMap<u64, PendingReply>>>,
        failed_token: u64,
        error: wasmtime::Error,
    ) {
        // A `call_concurrent` error is an unhealthy-instance boundary even
        // when Wasmtime returns it through the individual call future rather
        // than as the outer `run_concurrent` error. Drop the physical Store
        // before resolving any reply; sibling guest tasks remain attached to
        // that Store after their Rust futures are dropped.
        self.discard_store();
        let classified = super::error::classify_trap("interleaved guest call", error);
        let failed = drain_and_fail(ledger, ActrError::Unavailable(classified.to_string()));
        tracing::error!(
            token = failed_token,
            error = %classified,
            failed_calls = failed,
            rebuild_attempt = self.rebuilds + 1,
            "wasm guest call failed inside the resident region; store discarded, \
             triggering call and all in-flight siblings failed"
        );
    }

    fn fail_all_and_cancel(
        &mut self,
        ledger: &Arc<Mutex<HashMap<u64, PendingReply>>>,
        canceled_token: u64,
    ) {
        // Caller cancellation is not proof that a Component call stopped.
        // Collapse the physical Store before releasing its invocation permit
        // or any sibling reply, matching the timeout hard boundary.
        self.discard_store();
        let canceled = ledger
            .lock()
            .expect("reply ledger mutex poisoned")
            .remove(&canceled_token);
        drop(canceled);
        let failed = drain_and_fail(
            ledger,
            ActrError::Unavailable(
                "actr instance canceled; in-flight message may be retried".to_string(),
            ),
        );
        tracing::warn!(
            failed_siblings = failed,
            rebuild_attempt = self.rebuilds + 1,
            "wasm caller canceled an active resident-region invocation; store poisoned"
        );
    }

    fn discard_store(&mut self) {
        self.poisoned = true;
        self.serial_wait_since = None;
        if let Some(store) = self.store.as_mut() {
            store.data_mut().clear_invocations();
        }
        drop(self.store.take());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Resident-region internals (M5)
// ─────────────────────────────────────────────────────────────────────────────

/// One live invocation's reply sender, parked in the region-external ledger.
/// `Dispatch` replies carry `Bytes`; every barrier reply is unit.
enum PendingReply {
    Dispatch {
        reply: ReplySlot<Bytes>,
        _permit: QuotaPermit,
    },
    Unit {
        reply: ReplySlot<()>,
        _permit: QuotaPermit,
        _deadline: DeadlineGuard,
    },
}

/// A reply sender that remains outside the `run_concurrent` region while an
/// in-region future watches for receiver cancellation. `poll_closed` only
/// borrows the sender momentarily, so trap recovery can still take and resolve
/// it after every future in the region has been dropped.
struct ReplySlot<T> {
    sender: Arc<Mutex<Option<oneshot::Sender<ActrResult<T>>>>>,
}

impl<T> Clone for ReplySlot<T> {
    fn clone(&self) -> Self {
        Self {
            sender: Arc::clone(&self.sender),
        }
    }
}

impl<T> ReplySlot<T> {
    fn new(sender: oneshot::Sender<ActrResult<T>>) -> Self {
        Self {
            sender: Arc::new(Mutex::new(Some(sender))),
        }
    }

    fn send(&self, result: ActrResult<T>) {
        let sender = self
            .sender
            .lock()
            .expect("reply slot mutex poisoned")
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(result);
        }
    }

    async fn closed(&self) {
        poll_fn(|cx| {
            let mut sender = self.sender.lock().expect("reply slot mutex poisoned");
            match sender.as_mut() {
                Some(sender) => sender.poll_closed(cx),
                None => std::task::Poll::Ready(()),
            }
        })
        .await
    }
}

struct DeadlineGuard {
    abort: tokio::task::AbortHandle,
}

impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

fn arm_deadline(
    generation: u64,
    token: u64,
    deadline: tokio::time::Instant,
    deadline_tx: &mpsc::UnboundedSender<DeadlineExpired>,
) -> DeadlineGuard {
    let deadline_tx = deadline_tx.clone();
    let task = tokio::spawn(async move {
        crate::timer::sleep_until(crate::timer::ids::WASM_RESIDENT_DISPATCH, deadline).await;
        let _ = deadline_tx.send(DeadlineExpired { generation, token });
    });
    DeadlineGuard {
        abort: task.abort_handle(),
    }
}

impl PendingReply {
    fn fail(self, err: ActrError) {
        match self {
            PendingReply::Dispatch { reply, .. } => reply.send(Err(err)),
            PendingReply::Unit { reply, .. } => reply.send(Err(err)),
        }
    }
}

#[derive(Clone, Copy)]
struct DeadlineExpired {
    generation: u64,
    token: u64,
}

/// Structured ways a resident region ends. Region-wide traps surface as the
/// outer `run_concurrent` `Err`; individual generated calls may instead carry
/// a Store-fatal Wasmtime error through [`RegionExit::GuestCallFailed`].
enum RegionExit {
    /// `cmd_rx` closed (all handles dropped) and in-flight drained.
    Closed,
    /// Explicit `ActrCmd::Shutdown` barrier.
    Shutdown,
    /// The caller dropped a reply while its guest entry was still active.
    CallerCanceled(u64),
    /// The dispatch's inherited deadline or cancellation ended its request scope.
    RequestScopeEnded(u64),
    /// An individual `call_concurrent` future returned a Wasmtime error. This
    /// is fatal to the shared Store even when the outer region stayed alive.
    GuestCallFailed { token: u64, error: wasmtime::Error },
}

enum ResidentRunExit {
    Region(wasmtime::Result<RegionExit>),
    TimedOut(u64),
}

/// What the select loop should do after a barrier finishes.
enum BarrierNext {
    Continue,
    Shutdown,
    CallerCanceled(u64),
    GuestCallFailed { token: u64, error: wasmtime::Error },
}

/// The outcome of one in-flight dispatch future. A caller cancellation is
/// escalated to the outer supervisor, which drops the whole Store: Wasmtime 46
/// explicitly does not cancel a guest task when its `call_concurrent` future is
/// dropped.
enum DispatchOutcome {
    Completed(wasmtime::Result<Result<Vec<u8>, WitActrError>>),
    CallerCanceled,
    RequestScopeEnded,
    RejectedBeforeDispatch,
    CallerCanceledBeforeDispatch,
}

/// Force every individual Wasmtime call error onto the Store-fatal path. The
/// generated concurrent bindings return this error one layer inside
/// `run_concurrent`, so matching only the region's outer `Err` is insufficient.
enum GuestCallCompletion<T> {
    Completed(T),
    StoreFatal(wasmtime::Error),
}

fn guest_call_completion<T>(result: wasmtime::Result<T>) -> GuestCallCompletion<T> {
    match result {
        Ok(value) => GuestCallCompletion::Completed(value),
        Err(error) => GuestCallCompletion::StoreFatal(error),
    }
}

/// Drain the region-external ledger, failing every pending reply. Returns how
/// many were failed. Used on trap recovery and on unrecoverable teardown.
fn drain_and_fail(ledger: &Arc<Mutex<HashMap<u64, PendingReply>>>, err: ActrError) -> usize {
    let drained: Vec<PendingReply> = {
        let mut guard = ledger.lock().expect("reply ledger mutex poisoned");
        guard.drain().map(|(_, v)| v).collect()
    };
    let n = drained.len();
    for pending in drained {
        pending.fail(err.clone());
    }
    n
}

fn fail_pending_command(pending: &Arc<Mutex<Option<ActrCmd>>>, error: ActrError) {
    let command = pending
        .lock()
        .expect("pending barrier mutex poisoned")
        .take();
    let Some(command) = command else {
        return;
    };
    match command {
        ActrCmd::Dispatch { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActrCmd::Lifecycle { reply, .. }
        | ActrCmd::DataChunk { reply, .. }
        | ActrCmd::Hook { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActrCmd::Shutdown { done } => {
            if let Some(done) = done {
                let _ = done.send(());
            }
        }
    }
}

/// Commands abandoned while queued must never enter guest code. Shutdown has
/// no caller result and remains executable even if its optional completion
/// observer disappeared.
fn command_reply_is_closed(command: &ActrCmd) -> bool {
    match command {
        ActrCmd::Dispatch { reply, .. } => reply.is_closed(),
        ActrCmd::Lifecycle { reply, .. } => reply.is_closed(),
        ActrCmd::DataChunk { reply, .. } => reply.is_closed(),
        ActrCmd::Hook { reply, .. } => reply.is_closed(),
        ActrCmd::Shutdown { .. } => false,
    }
}

/// Map a completed dispatch outcome to the caller-facing [`ActrResult`],
/// matching the serial `handle` path's error shaping so gate-off and gate-on
/// are behaviourally identical for the same guest.
fn classify_dispatch(outcome: Result<Vec<u8>, WitActrError>) -> ActrResult<Bytes> {
    match outcome {
        Ok(bytes) => Ok(Bytes::from(bytes)),
        Err(wit_err) => Err(ActrError::Internal(format!(
            "workload dispatch failed: guest dispatch returned error: {:?}",
            wit_actr_error_to_proto(wit_err)
        ))),
    }
}

/// Map a completed barrier (lifecycle / data-chunk) outcome to a unit reply,
/// mirroring the serial path's `workload {label} failed: ...` shaping.
fn classify_unit(label: &str, res: Result<(), WitActrError>) -> ActrResult<()> {
    match res {
        Ok(()) => Ok(()),
        Err(wit_err) => Err(ActrError::Internal(format!(
            "workload {label} failed: {:?}",
            wit_actr_error_to_proto(wit_err)
        ))),
    }
}

/// The resident `select!` loop that runs *inside* the live `run_concurrent`
/// region. Accepts new commands off `cmd_rx`, drives dispatches concurrently in
/// a `FuturesUnordered`, and runs every non-dispatch command as a barrier.
// Keep the borrowed region state explicit: grouping it behind another owner
// would obscure which values must outlive every in-flight guest future.
#[allow(clippy::too_many_arguments)]
async fn resident_region(
    accessor: &Accessor<HostState>,
    bindings: &ActrWorkloadGuestV2,
    cmd_rx: &mut mpsc::Receiver<ActrCmd>,
    ledger: &Arc<Mutex<HashMap<u64, PendingReply>>>,
    pending_barrier: &Arc<Mutex<Option<ActrCmd>>>,
    deadline_tx: &mpsc::UnboundedSender<DeadlineExpired>,
    generation: u64,
    dispatch_timeout: Option<Duration>,
    limits: WasmRuntimeLimits,
) -> RegionExit {
    // One long-lived workload proxy for the whole region: each in-flight
    // `call_dispatch` future borrows it, so it must outlive the
    // `FuturesUnordered` (hoisted, exactly as the M0 spike does).
    let wl = bindings.actr_workload_workload();
    // The in-flight future also carries the dispatch's request_id/route_key
    // (#251) so the completion log correlates with the entry log by token.
    #[allow(clippy::type_complexity)]
    let mut inflight: FuturesUnordered<
        BoxFuture<'_, (u64, String, String, bool, DispatchOutcome)>,
    > = FuturesUnordered::new();
    let mut open = true;
    let mut fuel_budget = RegionFuelBudget::default();
    let mut deferred_reply_sweep = crate::timer::interval(
        crate::timer::ids::INFLIGHT_TTL_SWEEP,
        Duration::from_secs(5),
    );
    deferred_reply_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        // A queued barrier runs alone, only once every in-flight dispatch has
        // drained — this is the single-runner + lifecycle-ordering guarantee.
        let barrier = if inflight.is_empty() {
            pending_barrier
                .lock()
                .expect("pending barrier mutex poisoned")
                .take()
        } else {
            None
        };
        if let Some(barrier) = barrier {
            match run_barrier(
                accessor,
                bindings,
                ledger,
                deadline_tx,
                generation,
                barrier,
                limits,
                &mut fuel_budget,
            )
            .await
            {
                BarrierNext::Continue => continue,
                BarrierNext::Shutdown => return RegionExit::Shutdown,
                BarrierNext::CallerCanceled(token) => {
                    return RegionExit::CallerCanceled(token);
                }
                BarrierNext::GuestCallFailed { token, error } => {
                    return RegionExit::GuestCallFailed { token, error };
                }
            }
        }
        let barrier_pending = pending_barrier
            .lock()
            .expect("pending barrier mutex poisoned")
            .is_some();
        if !open && inflight.is_empty() && !barrier_pending {
            return RegionExit::Closed;
        }

        tokio::select! {
            biased;
            // Stop pulling new commands while a barrier is draining.
            maybe_cmd = cmd_rx.recv(), if open && !barrier_pending => {
                match maybe_cmd {
                    None => open = false,
                    Some(command) if command_reply_is_closed(&command) => continue,
                    Some(ActrCmd::Dispatch { envelope, ctx, invocation, host_abi, span, reply }) => {
                        // #390: scope-ended dispatch replies TimedOut without
                        // entering the guest (queued-work cancellation).
                        if let Some(scope) = ctx.scope.as_ref() {
                            if !scope.is_active() {
                                tracing::debug!(
                                    target: "actr_wasm_dispatch",
                                    request_id = %envelope.request_id,
                                    route_key = %envelope.route_key,
                                    "wasm dispatch rejected: request scope ended while queued"
                                );
                                let _ = reply.send(Err(ActrError::TimedOut));
                                continue;
                            }
                        }
                        // #251 request-path diagnostics: the envelope crosses
                        // from the host into the guest right below. Info-level
                        // so the polyglot e2e's default RUST_LOG=info captures
                        // it in server.log.
                        tracing::info!(
                            target: "actr_wasm_dispatch",
                            request_id = %envelope.request_id,
                            route_key = %envelope.route_key,
                            payload_type = "RpcReliable",
                            direction = ?envelope.direction.and_then(|raw| Direction::try_from(raw).ok()),
                            payload_len = envelope.payload.as_ref().map_or(0, |p| p.len()),
                            source_actr = ?invocation.caller_id,
                            target_actr = %invocation.self_id,
                            "wasm host dispatch entered: RpcEnvelope delivered into wasm guest"
                        );
                        let reply_deliver = ctx.reply_deliver();
                        let expects_response = ctx.expects_response();
                        let reply_enabled = reply_deliver.is_some();
                        let reply_claimed = ctx.reply_claimed_marker();
                        let reply_deadline = ctx.wasm_reply_deadline();
                        let permit = match acquire_invocation(&limits) {
                            Ok(permit) => permit,
                            Err(error) => {
                                tracing::warn!(
                                    target: "actr_wasm_dispatch",
                                    request_id = %envelope.request_id,
                                    route_key = %envelope.route_key,
                                    error = %error,
                                    "wasm dispatch rejected: invocation permit unavailable"
                                );
                                let _ = reply.send(Err(ActrError::Unavailable(error.to_string())));
                                continue;
                            }
                        };
                        let admission = accessor.with(|mut a| {
                            a.get().egress.as_ref().map(|broker| broker.authorize_inbound(&invocation, &envelope.route_key))
                        });
                        if let Some(Err(error)) = admission {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                        let wit_env = rpc_envelope_to_wit(&envelope);
                        // Token allocation moves inside the region: the store is
                        // owned by the region, so we go through the accessor (the
                        // host-import path already does the same).
                        let (token, live) = accessor.with(|mut a| {
                            let state = a.get();
                            let token = state.alloc_invocation_with_reply(
                                invocation.clone(),
                                host_abi,
                                reply_deliver,
                                expects_response,
                                reply_claimed,
                                reply_deadline,
                                ctx.scope.clone(),
                            );
                            (token, state.invocation_count())
                        });
                        let invocation_timeout = dispatch_timeout
                            .unwrap_or(limits.invocation_timeout)
                            .min(limits.invocation_timeout);
                        let scope = ctx.scope;
                        let deadline = tokio::time::Instant::now() + invocation_timeout;
                        let deadline = scope.as_ref().map_or(deadline, |scope| deadline.min(scope.deadline()));
                        let reply = ReplySlot::new(reply);
                        ledger
                            .lock()
                            .expect("reply ledger mutex poisoned")
                            .insert(token, PendingReply::Dispatch {
                                reply: reply.clone(),
                                _permit: permit,
                            });
                        if let Err(error) =
                            arm_region_budget(accessor, &limits, live, &mut fuel_budget)
                        {
                            return RegionExit::GuestCallFailed { token, error };
                        }
                        // #251: carried through the in-flight future so the
                        // completion log correlates with the entry log.
                        let dispatch_request_id = envelope.request_id.clone();
                        let dispatch_route_key = envelope.route_key.clone();
                        let inv = invocation_ctx_to_wit(
                            &invocation,
                            token,
                            expects_response,
                            reply_enabled,
                        );
                        let call = wl.call_dispatch(accessor, wit_env, inv);
                        let fut = async move {
                            let scope_ended = || scope.as_ref().is_some_and(|scope| !scope.is_active());
                            let outcome = if scope_ended() || tokio::time::Instant::now() >= deadline {
                                DispatchOutcome::RejectedBeforeDispatch
                            } else {
                                let mut deadline_guard = None;
                                let started = std::sync::atomic::AtomicBool::new(false);
                                let mut call = std::pin::pin!(call);
                                let call = poll_fn(|cx| {
                                    if deadline_guard.is_none() {
                                        deadline_guard = Some(arm_deadline(generation, token, deadline, deadline_tx));
                                    }
                                    started.store(true, std::sync::atomic::Ordering::Relaxed);
                                    call.as_mut().poll(cx)
                                });
                                tokio::select! {
                                    biased;
                                    _ = reply.closed() => {
                                        if started.load(std::sync::atomic::Ordering::Relaxed) {
                                            DispatchOutcome::CallerCanceled
                                        } else {
                                            DispatchOutcome::CallerCanceledBeforeDispatch
                                        }
                                    },
                                    _ = RequestScope::wait_cancelled(scope.as_deref()) => {
                                        if started.load(std::sync::atomic::Ordering::Relaxed) {
                                            DispatchOutcome::RequestScopeEnded
                                        } else {
                                            DispatchOutcome::RejectedBeforeDispatch
                                        }
                                    },
                                    result = call => {
                                        if scope_ended() {
                                            DispatchOutcome::RequestScopeEnded
                                        } else {
                                            DispatchOutcome::Completed(result)
                                        }
                                    }
                                }
                            };
                            (
                                token,
                                dispatch_request_id,
                                dispatch_route_key,
                                expects_response,
                                outcome,
                            )
                        };
                        inflight.push(fut.instrument(span).boxed());
                    }
                    Some(barrier) => {
                        *pending_barrier
                            .lock()
                            .expect("pending barrier mutex poisoned") = Some(barrier);
                    }
                }
            }
            Some((token, request_id, route_key, expects_response, outcome)) = inflight.next(), if !inflight.is_empty() => {
                let call = match outcome {
                    DispatchOutcome::Completed(result) => result,
                    DispatchOutcome::CallerCanceled => return RegionExit::CallerCanceled(token),
                    DispatchOutcome::RequestScopeEnded => return RegionExit::RequestScopeEnded(token),
                    DispatchOutcome::RejectedBeforeDispatch | DispatchOutcome::CallerCanceledBeforeDispatch => {
                        let live = accessor.with(|mut a| {
                            let state = a.get();
                            state.remove_invocation(token);
                            state.invocation_count()
                        });
                        if let Err(error) = clamp_region_budget(accessor, &limits, live, &mut fuel_budget) {
                            return RegionExit::GuestCallFailed { token, error };
                        }
                        let pending = ledger.lock().expect("reply ledger mutex poisoned").remove(&token);
                        if let Some(pending) = pending {
                            pending.fail(ActrError::TimedOut);
                        }
                        continue;
                    }
                };
                let call_result = match guest_call_completion(call) {
                    GuestCallCompletion::Completed(result) => result,
                    GuestCallCompletion::StoreFatal(error) => {
                        return RegionExit::GuestCallFailed { token, error };
                    }
                };
                let returned_deferred = matches!(
                    &call_result,
                    Ok(bytes) if bytes.as_slice() == DEFERRED_REPLY_SENTINEL
                );
                let (live, reply_completed, reply_claimed, fallback_deliver) = accessor.with(|mut a| {
                    let state = a.get();
                    if returned_deferred {
                        state.claim_invocation_reply(token);
                    }
                    let reply_completed = state.invocation_reply_completed(token);
                    let reply_claimed = state.invocation_reply_claimed(token);
                    let fallback_deliver = state.unclaimed_reply_deliver(token);
                    // A failed guest dispatch is completed by the pump below,
                    // not by a later guest reply import. Keep a token only
                    // for a successful, explicitly deferred reply.
                    let retain_for_reply = call_result.is_ok()
                        && state.invocation_reply_enabled(token)
                        && !reply_completed
                        && reply_claimed;
                    state.finish_invocation(token, retain_for_reply);
                    (
                        state.invocation_count(),
                        reply_completed,
                        reply_claimed,
                        fallback_deliver,
                    )
                });
                if let Err(error) =
                    clamp_region_budget(accessor, &limits, live, &mut fuel_budget)
                {
                    return RegionExit::GuestCallFailed { token, error };
                }
                let pending = ledger
                    .lock()
                    .expect("reply ledger mutex poisoned")
                    .remove(&token);
                if let Some(PendingReply::Dispatch { reply, .. }) = pending {
                    // #251: the host received the guest's dispatch outcome;
                    // log it before handing the bytes back to the reply tail
                    // so a caller-side timeout can be attributed to the guest
                    // vs the response send path.
                    let call_result = match (reply_completed, reply_claimed, call_result) {
                        (true, _, Ok(_)) | (false, true, Ok(_)) => Ok(Vec::new()),
                        (false, false, Ok(bytes)) if fallback_deliver.is_some() => {
                            fallback_deliver.expect("checked above").deliver(
                                actr_framework::ReplyOutcome {
                                    request_id: request_id.clone(),
                                    result: Ok(Bytes::from(bytes)),
                                    emit_response: expects_response,
                                },
                            );
                            Ok(Vec::new())
                        }
                        (_, _, result) => result,
                    };
                    let result = classify_dispatch(call_result);
                    match &result {
                        Ok(bytes) => tracing::info!(
                            target: "actr_wasm_dispatch",
                            request_id = %request_id,
                            route_key = %route_key,
                            response_len = bytes.len(),
                            "wasm dispatch completed: guest response returned to host"
                        ),
                        Err(e) => tracing::error!(
                            target: "actr_wasm_dispatch",
                            request_id = %request_id,
                            route_key = %route_key,
                            error = %e,
                            "wasm dispatch failed: guest dispatch returned error"
                        ),
                    }
                    reply.send(result);
                }
            }
            sweep_at = deferred_reply_sweep.tick() => {
                let (expired, live) = accessor.with(|mut access| {
                    let state = access.get();
                    let expired = state.sweep_expired_deferred_replies(
                        crate::lifecycle::dedup::INFLIGHT_TTL,
                        sweep_at,
                    );
                    (expired, state.invocation_count())
                });
                if expired != 0 {
                    tracing::warn!(
                        expired,
                        "timed out Component Model deferred replies and retired their tokens"
                    );
                    if let Err(error) =
                        clamp_region_budget(accessor, &limits, live, &mut fuel_budget)
                    {
                        return RegionExit::GuestCallFailed { token: 0, error };
                    }
                }
            }
        }
    }
}

/// Run one barrier command alone inside the region (in-flight already drained).
/// Registers its reply in the ledger *before* the guest call so a trap during
/// the barrier fails it via the outer supervisor.
// These are the same explicit borrowed region dependencies as resident_region;
// keeping them separate makes the barrier's cancellation boundaries visible.
#[allow(clippy::too_many_arguments)]
async fn run_barrier(
    accessor: &Accessor<HostState>,
    bindings: &ActrWorkloadGuestV2,
    ledger: &Arc<Mutex<HashMap<u64, PendingReply>>>,
    deadline_tx: &mpsc::UnboundedSender<DeadlineExpired>,
    generation: u64,
    cmd: ActrCmd,
    limits: WasmRuntimeLimits,
    fuel_budget: &mut RegionFuelBudget,
) -> BarrierNext {
    match cmd {
        ActrCmd::Lifecycle {
            phase,
            ctx,
            invocation,
            host_abi,
            span,
            reply,
        } => {
            if reply.is_closed() {
                return BarrierNext::Continue;
            }
            let _ = ctx;
            let permit = match acquire_invocation(&limits) {
                Ok(permit) => permit,
                Err(error) => {
                    let _ = reply.send(Err(ActrError::Unavailable(error.to_string())));
                    return BarrierNext::Continue;
                }
            };
            let (token, live) = accessor.with(|mut a| {
                let state = a.get();
                let token = state.alloc_invocation(invocation.clone(), host_abi);
                (token, state.invocation_count())
            });
            let inv = invocation_ctx_to_wit(&invocation, token, false, false);
            let reply = ReplySlot::new(reply);
            ledger.lock().expect("reply ledger mutex poisoned").insert(
                token,
                PendingReply::Unit {
                    reply: reply.clone(),
                    _permit: permit,
                    _deadline: arm_deadline(
                        generation,
                        token,
                        tokio::time::Instant::now() + limits.invocation_timeout,
                        deadline_tx,
                    ),
                },
            );
            if let Err(error) = arm_region_budget(accessor, &limits, live, fuel_budget) {
                return BarrierNext::GuestCallFailed { token, error };
            }
            let call = run_lifecycle_region(accessor, bindings, phase, inv).instrument(span);
            let res = tokio::select! {
                biased;
                _ = reply.closed() => return BarrierNext::CallerCanceled(token),
                result = call => result,
            };
            let call_result = match guest_call_completion(res) {
                GuestCallCompletion::Completed(result) => result,
                GuestCallCompletion::StoreFatal(error) => {
                    return BarrierNext::GuestCallFailed { token, error };
                }
            };
            let live = accessor.with(|mut a| {
                let state = a.get();
                state.remove_invocation(token);
                state.invocation_count()
            });
            if let Err(error) = clamp_region_budget(accessor, &limits, live, fuel_budget) {
                return BarrierNext::GuestCallFailed { token, error };
            }
            if let Some(PendingReply::Unit { reply, .. }) = ledger
                .lock()
                .expect("reply ledger mutex poisoned")
                .remove(&token)
            {
                reply.send(classify_unit(phase.panic_label(), call_result));
            }
            BarrierNext::Continue
        }
        ActrCmd::DataChunk {
            chunk,
            sender,
            invocation,
            host_abi,
            span,
            reply,
        } => {
            if reply.is_closed() {
                return BarrierNext::Continue;
            }
            let permit = match acquire_invocation(&limits) {
                Ok(permit) => permit,
                Err(error) => {
                    let _ = reply.send(Err(ActrError::Unavailable(error.to_string())));
                    return BarrierNext::Continue;
                }
            };
            let stream_id = chunk.stream_id.clone();
            let (token, live) = accessor.with(|mut a| {
                let state = a.get();
                let token = state.alloc_invocation(invocation.clone(), host_abi);
                (token, state.invocation_count())
            });
            let captured_token =
                accessor.with(|mut a| a.get().begin_stream_callback(&stream_id, token));
            let wit_chunk = proto_data_chunk_to_wit(chunk);
            let wit_sender = proto_actr_id_to_wit(&sender);
            let inv = invocation_ctx_to_wit(&invocation, token, false, false);
            let reply = ReplySlot::new(reply);
            ledger.lock().expect("reply ledger mutex poisoned").insert(
                token,
                PendingReply::Unit {
                    reply: reply.clone(),
                    _permit: permit,
                    _deadline: arm_deadline(
                        generation,
                        token,
                        tokio::time::Instant::now() + limits.invocation_timeout,
                        deadline_tx,
                    ),
                },
            );
            if let Err(error) = arm_region_budget(accessor, &limits, live, fuel_budget) {
                return BarrierNext::GuestCallFailed { token, error };
            }
            let call = run_data_chunk_region(accessor, bindings, wit_chunk, wit_sender, inv)
                .instrument(span);
            let res = tokio::select! {
                biased;
                _ = reply.closed() => return BarrierNext::CallerCanceled(token),
                result = call => result,
            };
            let call_result = match guest_call_completion(res) {
                GuestCallCompletion::Completed(result) => result,
                GuestCallCompletion::StoreFatal(error) => {
                    return BarrierNext::GuestCallFailed { token, error };
                }
            };
            let live = accessor.with(|mut a| {
                let state = a.get();
                state.end_stream_callback(captured_token, token);
                state.remove_invocation(token);
                state.invocation_count()
            });
            if let Err(error) = clamp_region_budget(accessor, &limits, live, fuel_budget) {
                return BarrierNext::GuestCallFailed { token, error };
            }
            if let Some(PendingReply::Unit { reply, .. }) = ledger
                .lock()
                .expect("reply ledger mutex poisoned")
                .remove(&token)
            {
                reply.send(classify_unit("on_data_chunk", call_result));
            }
            BarrierNext::Continue
        }
        ActrCmd::Hook {
            event,
            invocation,
            host_abi,
            span,
            reply,
            ..
        } => {
            if reply.is_closed() {
                return BarrierNext::Continue;
            }
            let permit = match acquire_invocation(&limits) {
                Ok(permit) => permit,
                Err(error) => {
                    let _ = reply.send(Err(ActrError::Unavailable(error.to_string())));
                    return BarrierNext::Continue;
                }
            };
            let (token, live) = accessor.with(|mut a| {
                let state = a.get();
                let token = state.alloc_invocation(invocation.clone(), host_abi);
                (token, state.invocation_count())
            });
            let inv = invocation_ctx_to_wit(&invocation, token, false, false);
            let reply = ReplySlot::new(reply);
            ledger.lock().expect("reply ledger mutex poisoned").insert(
                token,
                PendingReply::Unit {
                    reply: reply.clone(),
                    _permit: permit,
                    _deadline: arm_deadline(
                        generation,
                        token,
                        tokio::time::Instant::now() + limits.invocation_timeout,
                        deadline_tx,
                    ),
                },
            );
            if let Err(error) = arm_region_budget(accessor, &limits, live, fuel_budget) {
                return BarrierNext::GuestCallFailed { token, error };
            }
            let call = run_hook_region(accessor, bindings, event, inv).instrument(span);
            let res = tokio::select! {
                biased;
                _ = reply.closed() => return BarrierNext::CallerCanceled(token),
                result = call => result,
            };
            match guest_call_completion(res) {
                GuestCallCompletion::Completed(()) => {}
                GuestCallCompletion::StoreFatal(error) => {
                    return BarrierNext::GuestCallFailed { token, error };
                }
            }
            let live = accessor.with(|mut a| {
                let state = a.get();
                state.remove_invocation(token);
                state.invocation_count()
            });
            if let Err(error) = clamp_region_budget(accessor, &limits, live, fuel_budget) {
                return BarrierNext::GuestCallFailed { token, error };
            }
            if let Some(PendingReply::Unit { reply, .. }) = ledger
                .lock()
                .expect("reply ledger mutex poisoned")
                .remove(&token)
            {
                reply.send(Ok(()));
            }
            BarrierNext::Continue
        }
        ActrCmd::Shutdown { done } => {
            if let Some(done) = done {
                let _ = done.send(());
            }
            BarrierNext::Shutdown
        }
        // `Dispatch` is never routed here — it is handled in the select loop.
        ActrCmd::Dispatch { reply, .. } => {
            let _ = reply.send(Err(ActrError::Internal(
                "internal: dispatch reached the barrier path".to_string(),
            )));
            BarrierNext::Continue
        }
    }
}

/// Monotonic fuel accounting for one resident region.
///
/// Wasmtime exposes fuel per Store, not per concurrent guest task. Granting a
/// fresh slice for every admission lets a long-lived invocation steal an
/// unbounded sequence of slices from short-lived siblings. Instead, a busy
/// generation earns fuel only when it reaches a new concurrency high-water
/// mark. The high-water mark resets only after the Store becomes quiescent.
/// This preserves real concurrency while making admission churn fail closed.
#[derive(Debug, Default)]
struct RegionFuelBudget {
    peak_live: usize,
}

impl RegionFuelBudget {
    fn admission_target(&self, current_fuel: u64, live: usize, fuel_per_invocation: u64) -> u64 {
        let newly_earned = live.saturating_sub(self.peak_live);
        let additional =
            fuel_per_invocation.saturating_mul(u64::try_from(newly_earned).unwrap_or(u64::MAX));
        current_fuel
            .saturating_add(additional)
            .min(fuel_cap(fuel_per_invocation, live))
    }

    fn record_admission(&mut self, live: usize) {
        self.peak_live = self.peak_live.max(live);
    }

    fn completion_target(
        &mut self,
        current_fuel: u64,
        live: usize,
        fuel_per_invocation: u64,
    ) -> u64 {
        if live == 0 {
            self.peak_live = 0;
            0
        } else {
            current_fuel.min(fuel_cap(fuel_per_invocation, live))
        }
    }
}

/// Arm one newly admitted invocation without replenishing an existing busy
/// generation unless this admission establishes a new concurrency peak.
fn arm_region_budget(
    accessor: &Accessor<HostState>,
    limits: &WasmRuntimeLimits,
    live: usize,
    budget: &mut RegionFuelBudget,
) -> wasmtime::Result<()> {
    let target = accessor.with(|mut access| {
        let mut store = access.as_context_mut();
        let fuel = budget.admission_target(store.get_fuel()?, live, limits.fuel_per_invocation);
        store.set_fuel(fuel)?;
        if store.data().has_scoped_dispatch() {
            yield_at_each_epoch(&mut store);
        } else {
            store.epoch_deadline_trap();
            store.set_epoch_deadline(epoch_deadline_ticks(limits));
        }
        Ok::<u64, wasmtime::Error>(fuel)
    })?;
    budget.record_admission(live);
    tracing::trace!(
        live,
        target,
        peak = budget.peak_live,
        "armed resident wasm fuel budget"
    );
    Ok(())
}

/// Yield even during compute-only guest code so the outer deadline can run.
fn yield_at_each_epoch(store: &mut wasmtime::StoreContextMut<'_, HostState>) {
    store.epoch_deadline_async_yield_and_update(1);
    store.set_epoch_deadline(1);
}

fn clamp_region_budget(
    accessor: &Accessor<HostState>,
    limits: &WasmRuntimeLimits,
    live: usize,
    budget: &mut RegionFuelBudget,
) -> wasmtime::Result<()> {
    accessor.with(|mut access| {
        let mut store = access.as_context_mut();
        let fuel = budget.completion_target(store.get_fuel()?, live, limits.fuel_per_invocation);
        store.set_fuel(fuel)
    })
}

fn fuel_cap(fuel_per_invocation: u64, live: usize) -> u64 {
    fuel_per_invocation.saturating_mul(u64::try_from(live).unwrap_or(u64::MAX))
}

/// Grant egress only while one export is running. Deferred guest tasks can
/// finish replies with their own tokens before the next export gains egress.
async fn run_serial_export<T>(
    accessor: &Accessor<HostState>,
    token: u64,
    allow_egress: bool,
    call: impl std::future::Future<Output = wasmtime::Result<T>>,
) -> wasmtime::Result<T> {
    if !accessor.with(|mut access| access.get().egress.is_some()) {
        return call.await;
    }

    // Wasmtime counts guest tasks even after they return their result. Guest
    // threading is disabled on this engine so spawned threads cannot outlive
    // a tracked task and overlap the next authorized export.
    std::future::poll_fn(|cx| accessor.poll_no_interesting_tasks(cx)).await;
    accessor.with(|mut access| access.get().set_egress_token(allow_egress.then_some(token)));
    let result = call.await;
    accessor.with(|mut access| access.get().set_egress_token(None));
    result
}

/// Region-internal lifecycle-hook call (shared by the per-region serial methods
/// and the interleaved barrier path).
async fn run_lifecycle_region(
    accessor: &Accessor<HostState>,
    bindings: &ActrWorkloadGuestV2,
    phase: LifecyclePhase,
    inv: WitInvocationCtx,
) -> wasmtime::Result<Result<(), WitActrError>> {
    let wl = bindings.actr_workload_workload();
    match phase {
        LifecyclePhase::OnStart => wl.call_on_start(accessor, inv).await,
        LifecyclePhase::OnReady => wl.call_on_ready(accessor, inv).await,
        LifecyclePhase::OnStop => wl.call_on_stop(accessor, inv).await,
    }
}

/// Region-internal data-chunk call.
async fn run_data_chunk_region(
    accessor: &Accessor<HostState>,
    bindings: &ActrWorkloadGuestV2,
    wit_chunk: WitDataChunk,
    wit_sender: WitActrId,
    inv: WitInvocationCtx,
) -> wasmtime::Result<Result<(), WitActrError>> {
    bindings
        .actr_workload_workload()
        .call_on_data_chunk(accessor, wit_chunk, wit_sender, inv)
        .await
}

/// Region-internal observation-hook call. Extracted from `call_hook_event` so
/// both the per-region serial path (M4) and the interleaved barrier path (M5)
/// share exactly one copy of the thirteen-arm dispatch.
async fn run_hook_region(
    accessor: &Accessor<HostState>,
    bindings: &ActrWorkloadGuestV2,
    event: PackageHookEvent,
    inv: WitInvocationCtx,
) -> wasmtime::Result<()> {
    let wl = bindings.actr_workload_workload();
    match event {
        PackageHookEvent::SignalingConnecting => {
            wl.call_on_signaling_connecting(accessor, inv).await
        }
        PackageHookEvent::SignalingConnected => wl.call_on_signaling_connected(accessor, inv).await,
        PackageHookEvent::SignalingDisconnected => {
            wl.call_on_signaling_disconnected(accessor, inv).await
        }
        PackageHookEvent::WebSocketConnecting(event) => {
            wl.call_on_websocket_connecting(accessor, proto_peer_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::WebSocketConnected(event) => {
            wl.call_on_websocket_connected(accessor, proto_peer_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::WebSocketDisconnected(event) => {
            wl.call_on_websocket_disconnected(accessor, proto_peer_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::WebRtcConnecting(event) => {
            wl.call_on_webrtc_connecting(accessor, proto_peer_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::WebRtcConnected(event) => {
            wl.call_on_webrtc_connected(accessor, proto_peer_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::WebRtcDisconnected(event) => {
            wl.call_on_webrtc_disconnected(accessor, proto_peer_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::WebRtcStateChanged(state) => {
            wl.call_on_webrtc_state_changed(accessor, proto_webrtc_peer_state_to_wit(state), inv)
                .await
        }
        PackageHookEvent::CredentialRenewed(event) => {
            wl.call_on_credential_renewed(accessor, proto_credential_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::CredentialExpiring(event) => {
            wl.call_on_credential_expiring(accessor, proto_credential_event_to_wit(event), inv)
                .await
        }
        PackageHookEvent::MailboxBackpressure(event) => {
            wl.call_on_mailbox_backpressure(accessor, proto_backpressure_event_to_wit(event), inv)
                .await
        }
    }
}

#[cfg(test)]
mod resident_tests {
    use super::*;

    #[cfg(actr_wasm_fixture_available)]
    #[tokio::test]
    async fn scoped_service_registers_and_echoes_data_stream_chunks() {
        use crate::egress::{EgressBroker, EgressPermit, EgressPolicy, EgressRequest};
        use actr_pack::egress::{EgressPermissions, PackagePrivacyContract};

        struct DenyEgress;
        impl EgressPolicy for DenyEgress {
            fn authorize(&self, _: EgressRequest<'_>) -> actr_protocol::ActrResult<EgressPermit> {
                Err(ActrError::PermissionDenied("no outbound grants".into()))
            }

            fn authorize_inbound(
                &self,
                _: &InvocationContext,
                _: &str,
                _: &str,
                _: &str,
            ) -> actr_protocol::ActrResult<()> {
                Ok(())
            }
        }

        let limits = WasmRuntimeLimits::default();
        let host = crate::wasm::WasmHost::compile_with_limits(
            include_bytes!(concat!(env!("OUT_DIR"), "/wasm_actr_fixture.wasm")),
            &limits,
        )
        .unwrap();
        let mut workload = host
            .instantiate_scoped(
                None,
                Some(Arc::new(EgressBroker::new(
                    Arc::new(DenyEgress),
                    "test-package".into(),
                    PackagePrivacyContract {
                        sha256: "ab".repeat(32),
                        egress: EgressPermissions::default(),
                        dependency_digests: Default::default(),
                    },
                    None,
                ))),
            )
            .await
            .unwrap();
        assert!(workload.uses_explicit_reply_boundary());

        let operations = Arc::new(Mutex::new(Vec::new()));
        let observed = operations.clone();
        let bridge: HostAbiFn = Arc::new(move |operation| {
            observed.lock().unwrap().push(operation);
            Box::pin(async { HostOperationResult::Done })
        });
        let sender = ActrId {
            serial_number: 1,
            ..Default::default()
        };
        let ctx = InvocationContext {
            self_id: ActrId {
                serial_number: 2,
                ..Default::default()
            },
            caller_id: Some(sender.clone()),
            request_id: "scoped-stream-test".into(),
        };
        let envelope = |route: &str, payload: Vec<u8>| {
            RpcEnvelope {
                route_key: route.into(),
                request_id: ctx.request_id.clone(),
                direction: Some(actr_protocol::Direction::Request as i32),
                timeout_ms: 5_000,
                payload: Some(payload.into()),
                ..Default::default()
            }
            .encode_to_vec()
        };
        workload
            .handle(
                &envelope("test/register-scoped-stream", Vec::new()),
                ctx.clone(),
                &bridge,
            )
            .await
            .expect("register the scoped component's stream");
        let chunk = DataChunk {
            stream_id: "test/scoped-stream".into(),
            sequence: 1,
            payload: b"stream payload".as_slice().into(),
            ..Default::default()
        };
        workload
            .handle_data_chunk(chunk.clone(), sender.clone(), ctx.clone(), &bridge)
            .await
            .expect("deliver to the guest callback and forward its response");
        assert!(
            workload
                .handle(&envelope("test/double", vec![1, 0, 0, 0]), ctx, &bridge)
                .await
                .is_err(),
            "raw RPC must still be blocked",
        );

        let operations = operations.lock().unwrap();
        let [
            HostOperation::RegisterStream(registration),
            HostOperation::SendDataChunk(send),
        ] = operations.as_slice()
        else {
            panic!("expected one stream registration and one sent chunk");
        };
        assert_eq!(registration.stream_id, chunk.stream_id);
        assert_eq!(send.chunk, chunk);
        assert_eq!(
            send.payload_type,
            actr_protocol::PayloadType::StreamReliable as i32
        );
        assert_eq!(
            crate::workload::decode_dest(&send.dest),
            Some(actr_framework::Dest::Peer(sender))
        );
    }

    #[test]
    fn cancelled_egress_releases_slot_and_keeps_dispatched_id() {
        let active = ActiveEgress::default();
        let uncertain = EgressIds::default();
        let cancelled = EgressIds::default();
        let id = Arc::new(OnceLock::new());
        active.lock().unwrap().push(id.clone());
        let guard = EgressInFlight {
            active: active.clone(),
            uncertain: uncertain.clone(),
            cancelled: cancelled.clone(),
            id: id.clone(),
            completed: false,
        };
        id.set("sent-operation".into()).unwrap();
        drop(guard);
        assert!(active.lock().unwrap().is_empty());
        assert!(cancelled.lock().unwrap().contains("sent-operation"));
        assert!(uncertain.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn host_operation_preserves_connection_not_ready() {
        let host_abi: HostAbiFn = Arc::new(|_| {
            Box::pin(async {
                HostOperationResult::Error(ActrError::ConnectionNotReady(ConnectionNotReadyInfo {
                    retry_after_ms: Some(5_837),
                }))
            })
        });

        let result = run_host_operation(
            Some(host_abi),
            HostOperation::Discover(HostDiscoverV1::default()),
        )
        .await
        .expect("host operation");

        assert!(matches!(
            result,
            Err(WitActrError::ConnectionNotReady(
                wit2::ConnectionNotReadyInfo {
                    retry_after_ms: Some(5_837),
                }
            ))
        ));
    }

    #[test]
    fn inner_wasmtime_error_is_store_fatal() {
        let completion = guest_call_completion::<()>(Err(wasmtime::Error::msg("guest trap")));
        assert!(matches!(completion, GuestCallCompletion::StoreFatal(_)));
    }

    #[test]
    fn short_admission_churn_does_not_refill_a_long_lived_invocation() {
        const SLICE: u64 = 1_000;
        let mut budget = RegionFuelBudget::default();

        // The region is initially seeded with one slice. Reaching width two
        // earns the second and records the high-water mark.
        let mut fuel = budget.admission_target(SLICE, 1, SLICE);
        budget.record_admission(1);
        fuel = budget.admission_target(fuel, 2, SLICE);
        budget.record_admission(2);
        assert_eq!(fuel, 2 * SLICE);

        // The short sibling exits and the long-lived call then consumes most
        // of the remaining shared pool.
        fuel = budget.completion_target(fuel, 1, SLICE);
        assert_eq!(fuel, SLICE);
        fuel = 250;

        // Repeated 1 -> 2 -> 1 churn never earns another slice because the
        // busy generation already reached width two.
        for _ in 0..100 {
            fuel = budget.admission_target(fuel, 2, SLICE);
            budget.record_admission(2);
            assert_eq!(fuel, 250);
            fuel = budget.completion_target(fuel, 1, SLICE);
            assert_eq!(fuel, 250);
        }

        // Full quiescence starts a new generation, so a later independent
        // invocation receives its normal slice.
        assert_eq!(budget.completion_target(fuel, 0, SLICE), 0);
        fuel = budget.admission_target(0, 1, SLICE);
        budget.record_admission(1);
        assert_eq!(fuel, SLICE);
    }
}

#[cfg(test)]
#[path = "host_v2_preopen_tests.rs"]
mod preopen_tests;
