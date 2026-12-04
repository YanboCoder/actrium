use actr_framework::{
    Bytes, Context, DataChunk, Dest, MaybeSendBoxFuture, MediaSample as FrameworkMediaSample,
    ReplyOutcome,
};
use actr_hyper::context::RuntimeContext;
use actr_protocol::{ActrId, PayloadType};
use async_trait::async_trait;
use std::any::TypeId;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::run_on_tokio_runtime;
use crate::{ActrError, ActrResult};

/// Callback interface for DataChunk events.
///
/// Chunks of one stream are delivered to `on_stream` serially,
/// run-to-completion, strictly in arrival order; different streams run
/// independently (see `Context::register_stream`). Consequently `on_stream`
/// must not block waiting for a later chunk of the same stream — that chunk
/// is queued behind this call, so both stall forever (self-deadlock).
/// Finalize a stream out-of-band instead: a separate RPC the sender invokes
/// after the last chunk, or a background task watching shared reassembly
/// state. Reassemble and detect gaps by `DataChunk.sequence` — chunks are
/// dispatched in send order, but `StreamLatencyFirst` drops and reconnects
/// can lose in-flight chunks.
#[uniffi::export(callback_interface)]
#[async_trait]
pub trait DataChunkCallback: Send + Sync + 'static {
    /// Handle an incoming DataChunk.
    async fn on_stream(
        &self,
        chunk: crate::types::DataChunk,
        sender: crate::types::ActrId,
    ) -> ActrResult<()>;
}

/// Host callback for an Actr-bound Service reply stream.
#[uniffi::export(callback_interface)]
#[async_trait]
pub trait ServiceReplyStreamCallback: Send + Sync + 'static {
    async fn on_stream(
        &self,
        chunk: crate::types::DataChunk,
        sender: crate::types::ActrId,
    ) -> ActrResult<()>;

    /// Delivery stopped because the stream exceeded its replay-history budget.
    async fn on_history_full(&self);
}

pub(crate) fn bridge_data_chunk_callback(
    callback: Box<dyn DataChunkCallback>,
) -> impl Fn(DataChunk, ActrId) -> MaybeSendBoxFuture<'static, actr_protocol::ActrResult<()>> + Send + Sync
{
    let callback: Arc<dyn DataChunkCallback> = Arc::from(callback);
    move |chunk, sender| {
        let callback = callback.clone();
        Box::pin(async move {
            callback
                .on_stream(chunk.into(), sender.into())
                .await
                .map_err(actr_protocol::ActrError::from)
        })
    }
}

/// Callback interface for MediaTrack events.
#[uniffi::export(callback_interface)]
#[async_trait]
pub trait MediaTrackCallback: Send + Sync + 'static {
    /// Handle an incoming media sample from a WebRTC native track.
    async fn on_sample(
        &self,
        sample: crate::types::MediaSample,
        sender: crate::types::ActrId,
    ) -> ActrResult<()>;
}

/// Context provided to the workload
#[derive(uniffi::Object, Clone)]
pub struct ContextBridge {
    pub(crate) inner: RuntimeContext,
    reply_claimed: Arc<AtomicBool>,
}

impl ContextBridge {
    /// Try to create a ContextBridge from a generic Context implementation.
    ///
    /// This performs a runtime type check and fails if the context is not a
    /// `RuntimeContext`.
    pub(crate) fn try_from_context<C: Context + 'static>(ctx: &C) -> ActrResult<Arc<Self>> {
        if TypeId::of::<C>() != TypeId::of::<RuntimeContext>() {
            return Err(ActrError::Internal {
                msg: format!(
                    "Context type mismatch: expected RuntimeContext, got {}",
                    std::any::type_name::<C>()
                ),
            });
        }

        let runtime_ctx = unsafe { &*(ctx as *const C as *const RuntimeContext) };
        Ok(Arc::new(Self {
            inner: runtime_ctx.clone(),
            reply_claimed: Arc::new(AtomicBool::new(false)),
        }))
    }

    pub(crate) fn reply_was_claimed(&self) -> bool {
        self.reply_claimed.load(Ordering::Acquire)
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl ContextBridge {
    /// Current actr ID associated with this context.
    pub fn self_id(&self) -> crate::types::ActrId {
        self.inner.self_id().clone().into()
    }

    /// Caller actr ID when this context was created from an inbound actr call.
    pub fn caller_id(&self) -> Option<crate::types::ActrId> {
        self.inner.caller_id().cloned().map(Into::into)
    }

    /// Request ID associated with the current dispatch or lifecycle context.
    pub fn request_id(&self) -> String {
        self.inner.request_id().to_string()
    }

    /// Emit a workload-scoped log record through the runtime's context logging hook.
    pub fn log(&self, level: crate::types::LogLevel, msg: String) {
        self.inner.log(level.into(), &msg);
    }

    /// Call a remote actr via RPC (simplified for FFI)
    ///
    /// # Arguments
    /// - `target`: Target actr ID
    /// - `route_key`: RPC route key (e.g., "echo.EchoService.Echo")
    /// - `payload_type`: Payload transmission type (RpcReliable, RpcSignal, etc.)
    /// - `payload`: Request payload bytes (protobuf encoded)
    /// - `timeout_ms`: Timeout in milliseconds
    ///
    /// # Returns
    /// Response payload bytes (protobuf encoded)
    pub async fn call_raw(
        &self,
        target: crate::types::ActrId,
        route_key: String,
        payload_type: crate::types::PayloadType,
        payload: Vec<u8>,
        timeout_ms: i64,
    ) -> crate::error::ActrResult<Vec<u8>> {
        let target_id: ActrId = target.into();
        let proto_payload_type: PayloadType = payload_type.into();
        let inner = self.inner.clone();
        let resp = run_on_tokio_runtime("remote call", async move {
            inner
                .call_raw(
                    &Dest::Peer(target_id),
                    route_key,
                    proto_payload_type,
                    Bytes::from(payload),
                    timeout_ms,
                )
                .await
        })
        .await?;
        Ok(resp.to_vec())
    }

    /// Deliver a response through the current inbound RPC reply boundary.
    pub async fn reply_raw(&self, payload: Vec<u8>) -> crate::error::ActrResult<()> {
        let deliver = self
            .inner
            .reply_deliver()
            .ok_or_else(|| ActrError::Internal {
                msg: "reply_raw requires an EXPLICIT inbound RPC context".to_string(),
            })?;
        self.reply_claimed.store(true, Ordering::Release);
        deliver.deliver(ReplyOutcome {
            request_id: self.inner.request_id().to_string(),
            result: Ok(Bytes::from(payload)),
            emit_response: self.inner.expects_response(),
        });
        Ok(())
    }

    /// Deliver an error response through the current inbound RPC reply boundary.
    pub async fn reply_error(&self, error: ActrError) -> crate::error::ActrResult<()> {
        let deliver = self
            .inner
            .reply_deliver()
            .ok_or_else(|| ActrError::Internal {
                msg: "reply_error requires an EXPLICIT inbound RPC context".to_string(),
            })?;
        self.reply_claimed.store(true, Ordering::Release);
        deliver.deliver(ReplyOutcome {
            request_id: self.inner.request_id().to_string(),
            result: Err(error.into()),
            emit_response: self.inner.expects_response(),
        });
        Ok(())
    }

    /// Claim responsibility for delivering this invocation's response later.
    ///
    /// Generated EXPLICIT handlers call this before handing the movable reply
    /// handle to user code. It distinguishes a deliberately deferred reply
    /// from the return value of an older generated dispatcher, whose payload
    /// may legitimately encode to zero bytes.
    pub async fn claim_reply(&self) -> crate::error::ActrResult<()> {
        self.inner
            .reply_deliver()
            .ok_or_else(|| ActrError::Internal {
                msg: "claim_reply requires an EXPLICIT inbound RPC context".to_string(),
            })?;
        if !self.inner.claim_reply() {
            return Err(ActrError::Internal {
                msg: "claim_reply requires an EXPLICIT inbound RPC context".to_string(),
            });
        }
        self.reply_claimed.store(true, Ordering::Release);
        Ok(())
    }

    /// Send a one-way message to an actr (fire-and-forget)
    ///
    /// # Arguments
    /// - `target`: Target actr ID
    /// - `route_key`: RPC route key (e.g., "echo.EchoService.Echo")
    /// - `payload_type`: Payload transmission type (RpcReliable, RpcSignal, etc.)
    /// - `payload`: Message payload bytes (protobuf encoded)
    pub async fn tell_raw(
        &self,
        target: crate::types::ActrId,
        route_key: String,
        payload_type: crate::types::PayloadType,
        payload: Vec<u8>,
    ) -> crate::error::ActrResult<()> {
        let target_id: ActrId = target.into();
        let proto_payload_type: PayloadType = payload_type.into();
        let inner = self.inner.clone();
        run_on_tokio_runtime("remote tell", async move {
            inner
                .tell_raw(
                    &Dest::Peer(target_id),
                    route_key,
                    proto_payload_type,
                    Bytes::from(payload),
                )
                .await
        })
        .await
    }

    /// Send a DataChunk to a remote actr (Fast Path)
    ///
    /// # Arguments
    /// - `target`: Target actr ID
    /// - `chunk`: DataChunk containing stream_id, sequence, payload, etc.
    /// - `payload_type`: Stream lane selection for delivery guarantees.
    pub async fn send_data_chunk(
        &self,
        target: crate::types::ActrId,
        chunk: crate::types::DataChunk,
        payload_type: crate::types::PayloadType,
    ) -> crate::error::ActrResult<()> {
        let target_id: ActrId = target.into();
        let chunk: DataChunk = chunk.into();
        let payload_type: PayloadType = payload_type.into();
        self.inner
            .send_data_chunk(&Dest::Peer(target_id), chunk, payload_type)
            .await?;
        Ok(())
    }

    /// Register a DataChunk callback for a stream ID.
    ///
    /// Chunks of one stream are delivered to the callback serially,
    /// run-to-completion, in arrival order; different streams run
    /// independently. See [`DataChunkCallback`] for the resulting blocking
    /// constraint and reassembly rules.
    pub async fn register_stream(
        &self,
        stream_id: String,
        callback: Box<dyn DataChunkCallback>,
    ) -> crate::error::ActrResult<()> {
        self.inner
            .register_stream(stream_id, bridge_data_chunk_callback(callback))
            .await?;
        Ok(())
    }

    /// Unregister a DataChunk callback for a stream ID.
    pub async fn unregister_stream(&self, stream_id: String) -> crate::error::ActrResult<()> {
        self.inner.unregister_stream(&stream_id).await?;
        Ok(())
    }

    /// Discover an actr of the specified type
    ///
    /// # Arguments
    /// - `target_type`: Actr type to discover (publisher + name)
    ///
    /// # Returns
    /// The ActrId of a discovered actr
    pub async fn discover(
        &self,
        target_type: crate::types::ActrType,
    ) -> crate::error::ActrResult<crate::types::ActrId> {
        let proto_type: actr_protocol::ActrType = target_type.into();
        let id = self.inner.discover_route_candidate(&proto_type).await?;
        Ok(id.into())
    }

    /// Resolve a declared dependency alias to its canonical actr type.
    pub async fn resolve_dependency(
        &self,
        alias: String,
    ) -> crate::error::ActrResult<crate::types::ActrType> {
        let actr_type = self.inner.resolve_dependency(&alias).await?;
        Ok(actr_type.into())
    }

    /// Add a media track to the WebRTC connection with the target
    pub async fn add_media_track(
        &self,
        target: crate::types::ActrId,
        track_id: String,
        codec: String,
        media_type: String,
    ) -> crate::error::ActrResult<()> {
        let target_id: ActrId = target.into();
        self.inner
            .add_media_track(&Dest::Peer(target_id), &track_id, &codec, &media_type)
            .await?;
        Ok(())
    }

    /// Remove a media track from the WebRTC connection with the target.
    pub async fn remove_media_track(
        &self,
        target: crate::types::ActrId,
        track_id: String,
    ) -> crate::error::ActrResult<()> {
        let target_id: ActrId = target.into();
        self.inner
            .remove_media_track(&Dest::Peer(target_id), &track_id)
            .await?;
        Ok(())
    }

    /// Send a media sample via WebRTC native RTP track
    pub async fn send_media_sample(
        &self,
        target: crate::types::ActrId,
        track_id: String,
        sample: crate::types::MediaSample,
    ) -> crate::error::ActrResult<()> {
        let target_id: ActrId = target.into();
        let framework_sample: FrameworkMediaSample = sample.into();
        self.inner
            .send_media_sample(&Dest::Peer(target_id), &track_id, framework_sample)
            .await?;
        Ok(())
    }

    /// Register a callback for incoming media track samples
    pub async fn register_media_track(
        &self,
        track_id: String,
        callback: Box<dyn MediaTrackCallback>,
    ) -> crate::error::ActrResult<()> {
        let callback: Arc<dyn MediaTrackCallback> = Arc::from(callback);
        self.inner
            .register_media_track(track_id, move |sample, sender| {
                let callback = callback.clone();
                Box::pin(async move {
                    let sample: crate::types::MediaSample = sample.into();
                    let sender: crate::types::ActrId = sender.into();
                    callback
                        .on_sample(sample, sender)
                        .await
                        .map_err(actr_protocol::ActrError::from)
                })
            })
            .await?;
        Ok(())
    }

    /// Unregister a media track callback
    pub async fn unregister_media_track(&self, track_id: String) -> crate::error::ActrResult<()> {
        self.inner.unregister_media_track(&track_id).await?;
        Ok(())
    }
}
