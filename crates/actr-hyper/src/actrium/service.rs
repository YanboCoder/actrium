//! Service-side Actrium session wiring: system-route dispatch and the
//! current-policy business guard, sharing one session service and admission state.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use actr_protocol::{
    ActrError, ActrResult, DataChunk, Direction, MetadataEntry, RpcEnvelope, prost::Message as _,
};
use actrium_runtime::{
    AttachRequest, BusinessRequest, DetachRequest, GetStatusRequest, GuardedRequest,
    HeartbeatRequest, InMemorySessionService, MessageKind, ResumeRequest, SessionSecret,
    TakeoverRequest, request_proof, request_signing_bytes, verify_request_proof,
};
use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::Mutex;

use super::{
    guard_error, invalid_metadata, metadata, missing_verified_channel, session_actr_error,
    verified_channel,
};
use crate::lifecycle::{
    IncomingDispatchRequest, IncomingGuard, IncomingGuardError, IncomingGuardErrorCode,
    IncomingMetadata, IncomingStreamChunk, SessionMethod, SessionRegistry,
};

/// Takeover carries both the takeover approval and the complete new Attach
/// request; the Service verifies them as one atomic exchange.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TakeoverPayload {
    pub takeover: TakeoverRequest,
    pub attach: AttachRequest,
}

#[derive(Default)]
pub(crate) struct Shared {
    admitted: Mutex<HashMap<(String, String), Admitted>>,
    /// Pending outbound calls waiting for their response proof. A synchronous
    /// mutex lets the RPC-owned guard reclaim its entry even when the caller
    /// drops the future while suspended.
    pending: StdMutex<HashMap<String, PendingCall>>,
}

impl Shared {
    pub(crate) fn pending(&self) -> StdMutexGuard<'_, HashMap<String, PendingCall>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// An outbound call awaiting its response proof. Kept in the shared inbound
/// guard so responses from any peer can be verified in one place.
pub(crate) struct PendingCall {
    pub(crate) request: BusinessRequest,
    pub(crate) secret: SessionSecret,
}

/// Owns one pending response-proof entry for exactly as long as its RPC.
/// Dropping or aborting the call future therefore cannot leak its payload or
/// session secret into the long-lived node state.
pub(crate) struct PendingCallGuard {
    shared: Arc<Shared>,
    request_id: String,
}

impl PendingCallGuard {
    pub(crate) fn new(shared: Arc<Shared>, request_id: String, pending: PendingCall) -> Self {
        shared.pending().insert(request_id.clone(), pending);
        Self { shared, request_id }
    }
}

impl Drop for PendingCallGuard {
    fn drop(&mut self) {
        self.shared.pending().remove(&self.request_id);
    }
}

/// Lightweight metadata kept for signing a response to an admitted request.
/// The original request payload is intentionally excluded; the response proof
/// covers the response payload and these authority fields.
#[derive(Clone)]
struct ResponseContext {
    session_id: String,
    lease_epoch: u64,
    service_actr_id: String,
    channel_id: String,
    route: String,
    capability: String,
    request_id: String,
    issued_at: u64,
    deadline: u64,
    idempotency_key: Option<String>,
}

impl ResponseContext {
    fn from_request(request: &BusinessRequest) -> Self {
        Self {
            session_id: request.session_id.clone(),
            lease_epoch: request.lease_epoch,
            service_actr_id: request.service_actr_id.clone(),
            channel_id: request.channel_id.clone(),
            route: request.route.clone(),
            capability: request.capability.clone(),
            request_id: request.request_id.clone(),
            issued_at: request.issued_at,
            deadline: request.deadline,
            idempotency_key: request.idempotency_key.clone(),
        }
    }

    fn into_request(self, kind: MessageKind, payload: Vec<u8>) -> BusinessRequest {
        BusinessRequest {
            session_id: self.session_id,
            lease_epoch: self.lease_epoch,
            service_actr_id: self.service_actr_id,
            channel_id: self.channel_id,
            route: self.route,
            capability: self.capability,
            request_id: self.request_id,
            issued_at: self.issued_at,
            deadline: self.deadline,
            kind,
            idempotency_key: self.idempotency_key,
            payload,
            proof: Vec::new(),
        }
    }
}

struct Admitted {
    /// Held between mailbox arrival and dequeue; `None` once the request has
    /// been rechecked at dequeue or when no durable mailbox is involved.
    guarded: Option<GuardedRequest>,
    /// Metadata used to sign the response without retaining the request payload.
    signing: ResponseContext,
    /// Cached signing bytes of the admitted request, used for the dequeue
    /// byte-identical recheck.
    request_signing_bytes: Vec<u8>,
}

/// Dispatches the exact `actrium.session.v1` system routes into the session
/// service. Response signing reads the secret back from that registry so its
/// lifetime follows the registry's expiry, Detach, Takeover, and retention rules.
pub struct ActriumServiceRegistry {
    service: InMemorySessionService,
    shared: Arc<Shared>,
}

impl ActriumServiceRegistry {
    /// Builds the registry/guard pair over one session service. Install both
    /// on the same node; they share admission state and outbound pending calls
    /// so the guard can verify peer responses.
    pub(crate) fn new(
        service: InMemorySessionService,
        shared: Arc<Shared>,
    ) -> (Self, ActriumServiceGuard) {
        (
            Self {
                service: service.clone(),
                shared: shared.clone(),
            },
            ActriumServiceGuard {
                service,
                shared,
                front_events: None,
            },
        )
    }

    #[cfg(test)]
    pub(super) async fn detach_without_cleanup_for_test(
        &self,
        detach: DetachRequest,
        context: &crate::transport::VerifiedPeerContext,
    ) {
        let channel = verified_channel(context).expect("valid test channel");
        self.service
            .detach(detach, &channel)
            .await
            .expect("test session detaches");
    }
}

fn decode_payload<T: serde::de::DeserializeOwned>(envelope: &RpcEnvelope) -> ActrResult<T> {
    let payload = envelope.payload.as_deref().unwrap_or_default();
    serde_json::from_slice(payload)
        .map_err(|error| ActrError::InvalidArgument(format!("invalid session payload: {error}")))
}

fn encode_payload<T: serde::Serialize>(value: &T) -> ActrResult<Bytes> {
    serde_json::to_vec(value)
        .map(Bytes::from)
        .map_err(|error| ActrError::Internal(format!("session response encoding failed: {error}")))
}

#[async_trait]
impl SessionRegistry for ActriumServiceRegistry {
    async fn dispatch(
        &self,
        method: SessionMethod,
        request: IncomingDispatchRequest<'_>,
    ) -> ActrResult<Bytes> {
        let context = request
            .peer_context
            .as_deref()
            .ok_or_else(|| missing_verified_channel().into_actr_error())?;
        let channel = verified_channel(context).map_err(|error| error.into_actr_error())?;
        match method {
            SessionMethod::Attach => {
                let attach: AttachRequest = decode_payload(request.envelope)?;
                let outcome = self
                    .service
                    .attach(attach, &channel)
                    .await
                    .map_err(session_actr_error)?;
                encode_payload(&outcome.response)
            }
            SessionMethod::Resume => {
                let resume: ResumeRequest = decode_payload(request.envelope)?;
                let outcome = self
                    .service
                    .resume(resume, &channel)
                    .await
                    .map_err(session_actr_error)?;
                encode_payload(&outcome.response)
            }
            SessionMethod::Takeover => {
                let payload: TakeoverPayload = decode_payload(request.envelope)?;
                let outcome = self
                    .service
                    .takeover(payload.takeover, payload.attach, &channel)
                    .await
                    .map_err(session_actr_error)?;
                encode_payload(&outcome.response)
            }
            SessionMethod::Heartbeat => {
                let heartbeat: HeartbeatRequest = decode_payload(request.envelope)?;
                let outcome = self
                    .service
                    .heartbeat(heartbeat, &channel, None)
                    .await
                    .map_err(session_actr_error)?;
                encode_payload(&outcome)
            }
            SessionMethod::Detach => {
                let detach: DetachRequest = decode_payload(request.envelope)?;
                self.service
                    .detach(detach.clone(), &channel)
                    .await
                    .map_err(session_actr_error)?;
                self.shared
                    .admitted
                    .lock()
                    .await
                    .retain(|_, entry| entry.signing.session_id != detach.session_id);
                Ok(Bytes::new())
            }
            SessionMethod::GetStatus => {
                let status: GetStatusRequest = decode_payload(request.envelope)?;
                let outcome = self
                    .service
                    .status(&status.session_id)
                    .await
                    .map_err(session_actr_error)?;
                encode_payload(&outcome)
            }
        }
    }
}

/// Authorizes business delivery against the session's current policy.
///
/// Requests and tells are admitted at arrival and rechecked at durable
/// mailbox dequeue with the identical proof input; any mutation between the
/// two observations is rejected. Responses to Service-originated calls are
/// outside the v1 scope and fail closed instead of passing unauthenticated.
pub struct ActriumServiceGuard {
    service: InMemorySessionService,
    shared: Arc<Shared>,
    front_events: Option<crate::FrontEventRouter>,
}

impl ActriumServiceGuard {
    pub(crate) fn with_front_events(mut self, events: crate::FrontEventRouter) -> Self {
        self.front_events = Some(events);
        self
    }
}

struct ProofFields {
    session_id: String,
    lease_epoch: u64,
    service_actr_id: String,
    channel_id: String,
    capability: String,
    issued_at: u64,
    deadline: u64,
    idempotency_key: Option<String>,
    proof: Vec<u8>,
}

fn required(
    metadata: IncomingMetadata<'_>,
    key: &'static str,
) -> Result<String, IncomingGuardError> {
    metadata
        .get(key)
        .map_err(IncomingGuardError::invalid_metadata)?
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid_metadata(format!("missing session metadata `{key}`")))
}

fn required_u64(
    metadata: IncomingMetadata<'_>,
    key: &'static str,
) -> Result<u64, IncomingGuardError> {
    metadata
        .get_u64(key)
        .map_err(IncomingGuardError::invalid_metadata)?
        .ok_or_else(|| invalid_metadata(format!("missing session metadata `{key}`")))
}

fn proof_fields(metadata: IncomingMetadata<'_>) -> Result<ProofFields, IncomingGuardError> {
    let proof = hex::decode(required(metadata, metadata::PROOF)?)
        .map_err(|error| invalid_metadata(format!("invalid request proof encoding: {error}")))?;
    Ok(ProofFields {
        session_id: required(metadata, metadata::SESSION_ID)?,
        lease_epoch: required_u64(metadata, metadata::LEASE_EPOCH)?,
        service_actr_id: required(metadata, metadata::SERVICE_ACTR_ID)?,
        channel_id: required(metadata, metadata::CHANNEL_ID)?,
        capability: required(metadata, metadata::CAPABILITY)?,
        issued_at: required_u64(metadata, metadata::ISSUED_AT)?,
        deadline: required_u64(metadata, metadata::DEADLINE)?,
        idempotency_key: metadata
            .get(metadata::IDEMPOTENCY_KEY)
            .map_err(IncomingGuardError::invalid_metadata)?
            .map(str::to_owned),
        proof,
    })
}

impl ProofFields {
    fn into_request(
        self,
        route: String,
        request_id: String,
        kind: MessageKind,
        payload: Vec<u8>,
    ) -> BusinessRequest {
        BusinessRequest {
            session_id: self.session_id,
            lease_epoch: self.lease_epoch,
            service_actr_id: self.service_actr_id,
            channel_id: self.channel_id,
            route,
            capability: self.capability,
            request_id,
            issued_at: self.issued_at,
            deadline: self.deadline,
            kind,
            idempotency_key: self.idempotency_key,
            payload,
            proof: self.proof,
        }
    }
}

fn envelope_kind(envelope: &RpcEnvelope) -> Result<MessageKind, IncomingGuardError> {
    match envelope.direction {
        Some(value) if value == Direction::Request as i32 => Ok(MessageKind::Request),
        Some(value) if value == Direction::Tell as i32 => Ok(MessageKind::Tell),
        Some(value) if value == Direction::Response as i32 => Err(IncomingGuardError::new(
            IncomingGuardErrorCode::PermissionDenied,
            "responses to Service-originated calls are outside the v1 Actrium session scope"
                .to_string(),
        )),
        _ => Err(invalid_metadata("missing or unknown RPC direction")),
    }
}

fn envelope_request(
    envelope: &RpcEnvelope,
    metadata: IncomingMetadata<'_>,
) -> Result<BusinessRequest, IncomingGuardError> {
    let kind = envelope_kind(envelope)?;
    let fields = proof_fields(metadata)?;
    Ok(fields.into_request(
        envelope.route_key.clone(),
        envelope.request_id.clone(),
        kind,
        envelope.payload.as_deref().unwrap_or_default().to_vec(),
    ))
}

fn chunk_request(
    chunk: &DataChunk,
    metadata: IncomingMetadata<'_>,
) -> Result<BusinessRequest, IncomingGuardError> {
    let fields = proof_fields(metadata)?;
    Ok(fields.into_request(
        required(metadata, metadata::ROUTE)?,
        format!("{}:{}", chunk.stream_id, chunk.sequence),
        MessageKind::StreamChunk,
        chunk.payload.to_vec(),
    ))
}

fn response_payload_bytes(response: &RpcEnvelope) -> Result<Vec<u8>, IncomingGuardError> {
    match (&response.error, &response.payload) {
        (Some(error), None) => Ok(error.encode_to_vec()),
        (None, Some(payload)) => Ok(payload.to_vec()),
        (None, None) => Ok(Vec::new()),
        (Some(_), Some(_)) => Err(invalid_metadata(
            "a response must carry exactly one payload or error",
        )),
    }
}

fn verify_inbound_response(
    response: &RpcEnvelope,
    pending: PendingCall,
) -> Result<(), IncomingGuardError> {
    let proof = response
        .metadata
        .iter()
        .find(|entry| entry.key == metadata::PROOF)
        .ok_or_else(|| {
            IncomingGuardError::new(
                IncomingGuardErrorCode::PermissionDenied,
                "inbound response is missing its proof".to_string(),
            )
        })?;
    let proof = hex::decode(&proof.value).map_err(|error| {
        invalid_metadata(format!("invalid inbound response proof encoding: {error}"))
    })?;
    let payload = response_payload_bytes(response)?;
    let mut input = pending.request;
    input.kind = MessageKind::Response;
    input.payload = payload;
    input.proof = Vec::new();
    if verify_request_proof(pending.secret.as_bytes(), &input, &proof) {
        Ok(())
    } else {
        Err(IncomingGuardError::new(
            IncomingGuardErrorCode::PermissionDenied,
            "inbound response proof verification failed".to_string(),
        ))
    }
}

#[async_trait]
impl IncomingGuard for ActriumServiceGuard {
    async fn check(&self, request: IncomingDispatchRequest<'_>) -> Result<(), IncomingGuardError> {
        let envelope = request.envelope;

        // Inbound responses to our outbound peer calls are verified here, before
        // the pending caller is woken. Non-session responses have no pending entry
        // and pass through unchanged.
        if envelope.direction == Some(Direction::Response as i32) {
            let pending = self.shared.pending().remove(&envelope.request_id);
            if let Some(pending) = pending {
                verify_inbound_response(envelope, pending)?;
            }
            return Ok(());
        }

        let context = request
            .peer_context
            .as_deref()
            .ok_or_else(missing_verified_channel)?;
        let channel = verified_channel(context)?;
        let caller = request.caller.map(|(actr_id, _)| actr_id);
        if let Some(events) = &self.front_events
            && caller == Some(&context.peer_actr_id)
            && events.admits(envelope, caller)
        {
            // Front events are reliable Tells, not session-proved business RPCs.
            // The verified channel and the discovered Service identity authorize
            // only this declared route; FrontWorkload rechecks it before delivery.
            return Ok(());
        }
        let business = envelope_request(request.envelope, request.metadata)?;
        if business.request_id.is_empty() {
            return Err(invalid_metadata("business requests require a request id"));
        }
        let request_signing_bytes = request_signing_bytes(&business);
        let guard = self.service.guard();
        let admission_key = (business.session_id.clone(), business.request_id.clone());
        let mut admitted = self.shared.admitted.lock().await;
        if let Some(entry) = admitted.get_mut(&admission_key) {
            // A second observation of the same id is the durable-mailbox
            // dequeue recheck. The dequeued envelope must be byte-identical
            // to the admitted proof input; the registry additionally compares
            // the recorded fingerprint and the verified channel generation.
            if entry.request_signing_bytes != request_signing_bytes {
                return Err(IncomingGuardError::new(
                    IncomingGuardErrorCode::PermissionDenied,
                    "dequeued request differs from the admitted proof input".to_string(),
                ));
            }
            let Some(guarded) = entry.guarded.take() else {
                return Err(IncomingGuardError::new(
                    IncomingGuardErrorCode::PermissionDenied,
                    "request id has already been dispatched".to_string(),
                ));
            };
            let _dequeued = guard
                .dequeue(guarded, &channel)
                .await
                .map_err(guard_error)?;
            return Ok(());
        }
        let guarded = guard
            .authorize(business.clone(), &channel)
            .await
            .map_err(guard_error)?;
        admitted.insert(
            admission_key,
            Admitted {
                guarded: Some(guarded),
                signing: ResponseContext::from_request(&business),
                request_signing_bytes,
            },
        );
        Ok(())
    }

    async fn authenticate_response(
        &self,
        response: &mut RpcEnvelope,
    ) -> Result<(), IncomingGuardError> {
        // Sign an outbound response to an admitted inbound request. Inbound
        // response verification now happens in `check()` before the pending
        // caller is woken; this hook only produces the Service-side proof.
        let response_metadata = IncomingMetadata::new(&response.metadata);
        let Some(session_id) = response_metadata
            .get(metadata::SESSION_ID)
            .map_err(IncomingGuardError::invalid_metadata)?
        else {
            return Ok(());
        };
        let admitted = self.shared.admitted.lock().await;
        let Some(entry) = admitted.get(&(session_id.to_owned(), response.request_id.clone()))
        else {
            return Ok(());
        };
        let signing = entry.signing.clone();
        drop(admitted);
        let secret = self
            .service
            .session_secret(&signing.session_id)
            .await
            .ok_or_else(|| {
                IncomingGuardError::new(
                    IncomingGuardErrorCode::Revoked,
                    "the session is closed or expired".to_string(),
                )
            })?;

        let payload = response_payload_bytes(response)?;
        let mut proof_input = signing.into_request(MessageKind::Response, payload);
        let proof = request_proof(secret.as_bytes(), &proof_input);
        proof_input.proof = proof.clone();
        response
            .metadata
            .retain(|entry| entry.key != metadata::PROOF);
        response.metadata.push(MetadataEntry {
            key: metadata::PROOF.to_string(),
            value: hex::encode(proof),
        });
        Ok(())
    }

    async fn finish(
        &self,
        request_id: &str,
        metadata: IncomingMetadata<'_>,
    ) -> Result<(), IncomingGuardError> {
        let Some(session_id) = metadata
            .get(metadata::SESSION_ID)
            .map_err(IncomingGuardError::invalid_metadata)?
        else {
            return Ok(());
        };
        self.shared
            .admitted
            .lock()
            .await
            .remove(&(session_id.to_owned(), request_id.to_owned()));
        Ok(())
    }

    async fn check_stream(
        &self,
        request: IncomingStreamChunk<'_>,
    ) -> Result<(), IncomingGuardError> {
        let context = request
            .peer_context
            .as_deref()
            .ok_or_else(missing_verified_channel)?;
        let channel = verified_channel(context)?;
        let business = chunk_request(request.chunk, request.metadata())?;
        self.service
            .guard()
            .authorize(business, &channel)
            .await
            .map_err(guard_error)?;
        Ok(())
    }

    async fn check_registered_reply_stream(
        &self,
        request: IncomingStreamChunk<'_>,
    ) -> Result<(), IncomingGuardError> {
        // The registry selected a Host reply callback owned by this sender.
        // Actrium metadata still uses session policy.
        if self.front_events.is_some()
            && !request
                .metadata()
                .entries()
                .iter()
                .any(|entry| entry.key.starts_with("actrium."))
        {
            let context = request
                .peer_context
                .as_deref()
                .ok_or_else(missing_verified_channel)?;
            verified_channel(context)?;
            if request.sender == &context.peer_actr_id {
                return Ok(());
            }
        }
        self.check_stream(request).await
    }
}
