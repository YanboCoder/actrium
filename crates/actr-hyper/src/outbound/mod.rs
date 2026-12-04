//! Outbound Layer 2: Outbound gate abstraction layer
//!
//! Provides a unified outbound message sending interface for both in-process and cross-process communication.
//!
//! # Design Features
//!
//! - **Enum dispatch**: use enums instead of trait objects to avoid virtual calls
//! - **Zero-cost abstraction**: static dispatch with compile-time type selection
//! - **Unified API**: Host and Peer share the same method signatures

mod host_gate;
mod peer_gate;

pub(crate) use crate::transport::correlation::PendingRequestsMap;
pub use host_gate::HostGate;
pub use peer_gate::PeerGate;
pub(crate) use peer_gate::data_chunk_operation_id;
// Stream-scoped key contract: referenced by hook tests today; a stream-wide
// uncertain-delivery emitter adopts it when one lands.
#[allow(unused_imports)]
pub(crate) use peer_gate::data_stream_operation_id;

use actr_framework::{Bytes, MediaSample};
use actr_protocol::{ActrError, ActrId, ActrResult, PayloadType, RpcEnvelope};
use std::sync::{Arc, OnceLock};

use crate::request_scope::RequestScope;
use crate::transport::{PayloadTypeExt, RpcDeadline};

fn ensure_stream_payload_type(payload_type: PayloadType) -> ActrResult<()> {
    if !payload_type.is_stream() {
        return Err(ActrError::InvalidArgument(format!(
            "send_data_chunk requires a stream payload type, got {payload_type:?}"
        )));
    }

    Ok(())
}

/// Reject non-RPC payload types on the call/tell entry points.
///
/// Only `RpcReliable` and `RpcSignal` may carry an `RpcEnvelope`; stream and
/// media payload types must use `send_data_chunk` / `send_media_sample`.
pub(crate) fn ensure_rpc_payload_type(payload_type: PayloadType) -> ActrResult<()> {
    if !payload_type.is_rpc() {
        return Err(ActrError::InvalidArgument(format!(
            "call/tell requires an RPC payload type (RpcReliable or RpcSignal), got {payload_type:?}"
        )));
    }

    Ok(())
}

/// Gate enum for outbound messaging.
///
/// # Design Principles
///
/// - Use **enum dispatch** instead of trait objects to avoid virtual calls
/// - Preserve **zero-cost abstraction** with compile-time type selection
/// - Stay **fully outbound-only** with no inbound routing logic
///
/// # Performance
///
/// ```text
/// Internal structure of `Gate::send_request()`:
///   match self {
///       Gate::Host(gate) => gate.send_request(...),   // <- static dispatch
///       Gate::Peer(gate) => gate.send_request(...),   // <- static dispatch
///   }
///
/// Performance characteristics:
///   - no vtable lookup
///   - fully inlineable by the compiler
///   - CPU branch prediction hit rate above 95%
/// ```
#[derive(Clone)]
pub(crate) enum Gate {
    /// Host: in-process outbound transport with zero serialization.
    Host(Arc<HostGate>),

    /// Peer: cross-process outbound transport using Protobuf serialization.
    Peer(Arc<PeerGate>),
}

impl Gate {
    /// Scope handoff registry for the in-process lane (#390). Returns
    /// `None` for the peer gate: scope markers never leave the process.
    pub(crate) fn inproc_scope_registry(
        &self,
    ) -> Option<&crate::request_scope::ScopeHandoffRegistry> {
        match self {
            Gate::Host(gate) => Some(gate.scope_registry()),
            Gate::Peer(_) => None,
        }
    }

    /// Send a request and wait for the response with an explicit `PayloadType`.
    pub(crate) async fn send_request_with_type(
        &self,
        target_id: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
        deadline: RpcDeadline,
    ) -> ActrResult<Bytes> {
        match self {
            Gate::Host(gate) => {
                gate.send_request_with_type_until(target_id, payload_type, None, envelope, deadline)
                    .await
            }
            Gate::Peer(gate) => {
                gate.send_request_with_type_until(target_id, payload_type, envelope, deadline)
                    .await
            }
        }
    }

    /// Send a one-way message with an explicit `PayloadType`.
    pub(crate) async fn send_message_with_type(
        &self,
        target: &ActrId,
        payload_type: PayloadType,
        envelope: RpcEnvelope,
        deadline: RpcDeadline,
        dispatch_id: Option<&OnceLock<String>>,
    ) -> ActrResult<()> {
        match self {
            Gate::Host(gate) => {
                let request_id = dispatch_id.map(|_| envelope.request_id.clone());
                let result = gate
                    .send_message_with_type_until(target, payload_type, None, envelope, deadline)
                    .await;
                if let (Some(dispatch_id), Some(request_id)) = (dispatch_id, request_id) {
                    if result.is_ok() || matches!(result, Err(ActrError::DeliveryUncertain { .. }))
                    {
                        let _ = dispatch_id.set(request_id);
                    }
                }
                result
            }
            Gate::Peer(gate) => {
                gate.send_scoped_tell_with_type_until(
                    target,
                    payload_type,
                    envelope,
                    deadline,
                    dispatch_id,
                )
                .await
            }
        }
    }

    /// Send a media sample over native WebRTC media transport.
    ///
    /// # Parameters
    ///
    /// - `target`: target actr ID
    /// - `track_id`: media track identifier
    /// - `sample`: media sample data
    ///
    /// # Semantics
    ///
    /// - Supported only for `Peer` (WebRTC)
    /// - `Host` returns `NotImplemented`
    /// - Uses `RTCRtpSender` without protobuf overhead
    pub(crate) async fn send_media_sample(
        &self,
        target: &ActrId,
        track_id: &str,
        sample: MediaSample,
    ) -> ActrResult<()> {
        match self {
            Gate::Host(_gate) => {
                // Host does not support MediaTrack (WebRTC-specific feature)
                Err(ActrError::NotImplemented(
                    "MediaTrack is only supported for remote actrs via WebRTC".to_string(),
                ))
            }
            Gate::Peer(gate) => gate.send_media_sample(target, track_id, sample).await,
        }
    }

    /// Add a media track to the WebRTC connection
    pub(crate) async fn add_media_track(
        &self,
        target: &ActrId,
        track_id: &str,
        codec: &str,
        media_type: &str,
    ) -> ActrResult<()> {
        match self {
            Gate::Host(_gate) => Err(ActrError::NotImplemented(
                "MediaTrack is only supported for remote actrs via WebRTC".to_string(),
            )),
            Gate::Peer(gate) => {
                gate.add_media_track(target, track_id, codec, media_type)
                    .await
            }
        }
    }

    /// Remove a media track from the WebRTC connection.
    pub(crate) async fn remove_media_track(
        &self,
        target: &ActrId,
        track_id: &str,
    ) -> ActrResult<()> {
        match self {
            Gate::Host(_gate) => Err(ActrError::NotImplemented(
                "MediaTrack is only supported for remote actrs via WebRTC".to_string(),
            )),
            Gate::Peer(gate) => gate.remove_media_track(target, track_id).await,
        }
    }

    /// Send a `DataChunk` over the Fast Path.
    ///
    /// # Parameters
    ///
    /// - `target`: target actr ID
    /// - `payload_type`: `PayloadType` such as `StreamReliable` or `StreamLatencyFirst`
    /// - `stream_id`: `DataChunk` identifier already known before serialization
    /// - `data`: serialized `DataChunk` bytes
    ///
    /// # Semantics
    ///
    /// - Host: sends through an `mpsc` channel
    /// - Peer: sends through WebRTC DataChannel or WebSocket
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_data_chunk(
        &self,
        target: &ActrId,
        payload_type: actr_protocol::PayloadType,
        stream_id: &str,
        data: Bytes,
        deadline: RpcDeadline,
        operation_id: &str,
        scope: Option<&RequestScope>,
    ) -> ActrResult<()> {
        match self {
            Gate::Host(gate) => {
                gate.send_data_chunk_until(
                    target,
                    payload_type,
                    stream_id,
                    data,
                    deadline,
                    operation_id,
                )
                .await
            }
            Gate::Peer(gate) => {
                gate.send_data_chunk_scoped_until(
                    target,
                    payload_type,
                    stream_id,
                    data,
                    deadline,
                    operation_id,
                    scope,
                )
                .await
            }
        }
    }
}
