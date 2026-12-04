//! Package Echo Client Guest — cdylib workload for the client host.
//!
//! Implements the transparent proxy for `echo.EchoService.Echo`:
//! 1. Resolve the `EchoService` dependency alias and discover it (cached after
//!    first success)
//! 2. Call `echo.EchoService.Echo` on the remote server
//! 3. Return the reply to the host
//! 4. On failure with a cached target, clear cache and retry once

pub mod echo {
    include!(concat!(env!("OUT_DIR"), "/echo.rs"));
}

use actr_framework::{Context, MessageDispatcher, Workload, entry};
use actr_protocol::{ActrResult, ActrError, ActrId, RpcEnvelope, RpcRequest};
use async_trait::async_trait;
use bytes::Bytes;
use prost::Message as ProstMessage;

use echo::{EchoRequest, EchoResponse};

const ECHO_SERVICE_ALIAS: &str = "EchoService";

impl RpcRequest for EchoRequest {
    type Response = EchoResponse;

    fn route_key() -> &'static str {
        "echo.EchoService.Echo"
    }

    fn payload_type() -> actr_protocol::PayloadType {
        actr_protocol::PayloadType::RpcReliable
    }
}

/// Client guest workload — holds cached server ActrId.
pub struct ClientGuestWorkload {
    cached_server_id: std::cell::Cell<Option<ActrId>>,
}

impl Default for ClientGuestWorkload {
    fn default() -> Self {
        Self {
            cached_server_id: std::cell::Cell::new(None),
        }
    }
}

// Safety: cdylib guest is single-threaded (host serializes actr_handle calls).
unsafe impl Send for ClientGuestWorkload {}
unsafe impl Sync for ClientGuestWorkload {}

pub struct ClientGuestDispatcher;

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl MessageDispatcher for ClientGuestDispatcher {
    type Workload = ClientGuestWorkload;

    async fn dispatch<C: Context>(
        workload: &Self::Workload,
        envelope: RpcEnvelope,
        ctx: &C,
    ) -> ActrResult<Bytes> {
        match envelope.route_key.as_str() {
            "echo.EchoService.Echo" => {
                let payload = envelope.payload.unwrap_or_default();
                let req = EchoRequest::decode(payload.as_ref())
                    .map_err(|e| ActrError::DecodeFailure(format!("decode EchoRequest: {e}")))?;

                let resp = proxy_echo(workload, ctx, req).await?;
                Ok(Bytes::from(resp.encode_to_vec()))
            }
            _ => Err(ActrError::UnknownRoute(envelope.route_key)),
        }
    }
}

async fn proxy_echo<C: Context>(
    workload: &ClientGuestWorkload,
    ctx: &C,
    req: EchoRequest,
) -> ActrResult<EchoResponse> {
    let server_id = resolve_server(workload, ctx).await?;

    let echo_req = EchoRequest {
        message: req.message.clone(),
    };

    match ctx
        .call(
            &actr_framework::Dest::Peer(server_id.clone()),
            echo_req,
            30_000,
        )
        .await
    {
        Ok(resp) => Ok(resp),
        Err(e) => {
            // Cache miss: clear cached id and retry once with fresh discovery
            workload.cached_server_id.set(None);
            let fresh_id = discover_server(ctx).await?;
            workload.cached_server_id.set(Some(fresh_id.clone()));

            let echo_req2 = EchoRequest {
                message: req.message.clone(),
            };
            ctx.call(&actr_framework::Dest::Peer(fresh_id), echo_req2, 30_000)
                .await
                .map_err(|e2| {
                    ActrError::Internal(format!(
                        "retry after cache clear failed: {e2} (original: {e})"
                    ))
                })
        }
    }
}

async fn resolve_server<C: Context>(
    workload: &ClientGuestWorkload,
    ctx: &C,
) -> ActrResult<ActrId> {
    if let Some(id) = workload.cached_server_id.take() {
        workload.cached_server_id.set(Some(id.clone()));
        return Ok(id);
    }
    let id = discover_server(ctx).await?;
    workload.cached_server_id.set(Some(id.clone()));
    Ok(id)
}

async fn discover_server<C: Context>(ctx: &C) -> ActrResult<ActrId> {
    let target_type = ctx.resolve_dependency(ECHO_SERVICE_ALIAS).await?;
    ctx.discover_route_candidate(&target_type).await
}

impl Workload for ClientGuestWorkload {
    type Dispatcher = ClientGuestDispatcher;
}

entry!(ClientGuestWorkload);
