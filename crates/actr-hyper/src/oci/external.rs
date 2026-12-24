//! Narrow OCI transport for an independently supervised Guest.
//!
//! The trusted host authenticates the socket peer, grants and caller. There
//! is no HostRequest service on this transport. A failed or cancelled exchange
//! consumes the socket, so a late reply cannot serve a different invocation.
use super::session::{SessionGate, denied};
use actr_protocol::{
    ActrError, ActrId, ActrResult, Direction, RpcEnvelope,
    oci::{self, Body, Frame, HostOperation, HostRequest, Invocation, InvocationKind},
    verifier::{now_ms, rpc::Claims},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UnixStream, time::timeout};
use uuid::Uuid;

const HOST_CALL_BODY_LIMIT: usize = 64 * 1024;
const HOST_CALL_RESPONSE_LIMIT: usize = 256 * 1024;
const HOST_CALL_MAX_TIMEOUT: Duration = Duration::from_secs(30);

/// Explicitly authorized outbound dependency binding for a detached OCI Guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalDependencyGrant {
    pub target: ActrId,
    pub routes: BTreeSet<String>,
}

pub struct ExternalGuest {
    service: ActrId,
    gate: Arc<SessionGate>,
    connection: Option<UnixStream>,
    token: Vec<u8>,
    sequence: u64,
    dependencies: BTreeMap<String, ExternalDependencyGrant>,
    last_guest_sequence: Option<u64>,
}

fn invalid() -> ActrError {
    ActrError::DecodeFailure("invalid external OCI exchange".into())
}

impl ExternalGuest {
    /// Use the registered identity and the capabilities of the verified manifest.
    pub async fn start(
        stream: UnixStream,
        id: ActrId,
        capabilities: Vec<String>,
        gate: Arc<SessionGate>,
    ) -> ActrResult<Self> {
        Self::start_with_dependencies(stream, id, capabilities, gate, BTreeMap::new()).await
    }

    /// Use the registered identity, verified manifest capabilities, and bound dependency grants.
    pub async fn start_with_dependencies(
        stream: UnixStream,
        id: ActrId,
        capabilities: Vec<String>,
        gate: Arc<SessionGate>,
        dependencies: BTreeMap<String, ExternalDependencyGrant>,
    ) -> ActrResult<Self> {
        if !dependencies.is_empty() && !capabilities.iter().any(|cap| cap == "actr.call") {
            return Err(denied());
        }
        for grant in dependencies.values() {
            if grant.target == id || grant.target.realm != id.realm || grant.routes.is_empty() {
                return Err(denied());
            }
        }
        let mut guest = Self {
            gate,
            service: id.clone(),
            connection: Some(stream),
            token: Uuid::new_v4().as_bytes().to_vec(),
            sequence: 0,
            dependencies,
            last_guest_sequence: None,
        };
        let hello = oci::Hello {
            major: oci::MAJOR,
            minor: oci::MINOR,
            actr: Some(id.clone()),
            capabilities: capabilities.clone(),
        };
        let response = guest.exchange(Body::Hello(hello)).await?;
        if !matches!(response,Body::HelloAck(ack) if ack.major==oci::MAJOR && ack.minor==oci::MINOR && ack.capabilities==capabilities)
        {
            return Err(invalid());
        }
        for kind in [InvocationKind::Start, InvocationKind::Ready] {
            if !guest.invoke(kind, None, id.clone(), None).await?.is_empty() {
                return Err(invalid());
            }
        }
        Ok(guest)
    }
    /// Forward a peer call only after Hyper has authenticated the caller
    /// and applied the Service ACL. Derive the caller from the request context.
    pub async fn dispatch_authenticated(
        &mut self,
        envelope: RpcEnvelope,
        ctx: &impl actr_framework::Context,
    ) -> ActrResult<Vec<u8>> {
        self.dispatch_with_verifier(envelope, ctx, crate::verifier::measured_inbound)
            .await
    }

    // The verifier is private to this module. The public path always uses the
    // authenticated dispatch context; unit tests can inject controlled facts.
    async fn dispatch_with_verifier<F>(
        &mut self,
        envelope: RpcEnvelope,
        ctx: &impl actr_framework::Context,
        verify: F,
    ) -> ActrResult<Vec<u8>>
    where
        F: Fn(&ActrId, &ActrId, &RpcEnvelope) -> ActrResult<(Claims, [u8; 32])>,
    {
        let caller = ctx.caller_id().ok_or_else(denied)?;
        if ctx.self_id() != &self.service
            || ctx.request_id() != envelope.request_id
            || caller.realm != self.service.realm
            || caller == &self.service
            || ActrId::from_string_repr(&caller.to_string_repr())
                .as_ref()
                .ok()
                != Some(caller)
        {
            return Err(denied());
        }
        let service = self.service.clone();
        let (claims, binding) = verify(caller, &service, &envelope)?;
        let gate = Arc::clone(&self.gate);
        let mut permit = gate.begin(&envelope, &claims)?;
        let time_limit = if envelope.direction == Some(Direction::Tell as i32) {
            Duration::from_secs(30)
        } else {
            Duration::from_millis(u64::try_from(envelope.timeout_ms).map_err(|_| denied())?)
        };
        let fallback = actr_framework::ReplyDeadline::now()
            .checked_add(time_limit)
            .ok_or_else(denied)?;
        let business_deadline = ctx
            .reply_deadline()
            .map_or(fallback, |deadline| std::cmp::min(deadline, fallback));
        let request = envelope.clone();
        let request_id = request.request_id.clone();
        let result = {
            let exchange = self.invoke_dispatch(
                envelope,
                caller.clone(),
                (binding, claims.not_after_ms),
                ctx,
                business_deadline,
            );
            tokio::pin!(exchange);
            loop {
                // Check the authenticated channel again, not just its identity
                // at dispatch entry. Polling also covers a transport closing
                // while the Guest is still computing a response.
                let deadline =
                    match verify(caller, &service, &request).and_then(|(fresh, scope)| {
                        if scope == binding {
                            gate.check(&mut permit, &fresh)
                        } else {
                            Err(denied())
                        }
                    }) {
                        Ok(deadline) => deadline,
                        Err(_) => break None,
                    };
                let wait = Duration::from_millis(deadline.saturating_sub(now_ms()).min(100)).min(
                    business_deadline
                        .saturating_duration_since(actr_framework::ReplyDeadline::now()),
                );
                if wait.is_zero() {
                    break None;
                }
                tokio::select! {
                    biased;
                    changed = permit.changed.changed() => {
                        if changed.is_err() {
                            break None;
                        }
                    }
                    _ = crate::timer::sleep(crate::timer::ids::PEER_RPC_AUTHORIZATION_RECHECK, wait) => {}
                    reply = &mut exchange => {
                        if verify(caller, &service, &request)
                            .and_then(|(fresh, scope)| if scope == binding { gate.check(&mut permit, &fresh) } else { Err(denied()) })
                            .is_err()
                            || business_deadline <= actr_framework::ReplyDeadline::now()
                        {
                            break None;
                        }
                        break Some(reply);
                    }
                }
            }
        };
        match result {
            Some(reply) => reply,
            None => {
                // A dropped exchange may already have reached the Guest.
                // Close the transport and never let a late reply be reused.
                self.connection = None;
                Err(ActrError::DeliveryUncertain {
                    operation_id: request_id,
                    cause: "external OCI authorization was withdrawn during delivery".into(),
                })
            }
        }
    }
    async fn invoke_dispatch(
        &mut self,
        envelope: RpcEnvelope,
        caller: ActrId,
        measured: ([u8; 32], u64),
        ctx: &impl actr_framework::Context,
        business_deadline: actr_framework::ReplyDeadline,
    ) -> ActrResult<Vec<u8>> {
        let request_id = envelope.request_id.clone();
        let expects_response = envelope.direction != Some(Direction::Tell as i32);
        let inv_token = Uuid::new_v4().as_bytes().to_vec();
        let inv_seq = self.sequence;
        let mut stream = self
            .connection
            .take()
            .ok_or_else(|| ActrError::Unavailable("external OCI Guest is closed".into()))?;
        let request = Frame {
            session: self.token.clone(),
            sequence: inv_seq,
            body: Some(Body::Invoke(Invocation {
                kind: InvocationKind::Dispatch as i32,
                caller: Some(caller),
                envelope: Some(envelope),
                token: inv_token.clone(),
                request_id: request_id.clone(),
                expects_response,
                observation: None,
                measured_channel: measured.0.to_vec(),
                measured_until_ms: measured.1,
            })),
        };
        let uncertain = |cause: &str| ActrError::DeliveryUncertain {
            operation_id: request_id.clone(),
            cause: cause.into(),
        };
        let exchange_result: ActrResult<ActrResult<Vec<u8>>> = async {
            timeout(
                Duration::from_secs(30),
                oci::write_frame(&mut stream, &request),
            )
            .await
            .map_err(|_| ActrError::TimedOut)?
            .map_err(|_| invalid())?;
            loop {
                let remaining = business_deadline
                    .saturating_duration_since(actr_framework::ReplyDeadline::now())
                    .min(Duration::from_secs(30));
                if remaining.is_zero() {
                    return Err(ActrError::TimedOut);
                }
                let reply = timeout(remaining, oci::read_frame(&mut stream))
                    .await
                    .map_err(|_| ActrError::TimedOut)?
                    .map_err(|_| invalid())?;
                if reply.session != request.session {
                    return Err(invalid());
                }
                match reply.body.ok_or_else(invalid)? {
                    Body::InvokeResult(result)
                        if reply.sequence == inv_seq && result.outcome.is_some() =>
                    {
                        return Ok(result.into_actr_result());
                    }
                    Body::HostRequest(host_req) => {
                        if self
                            .last_guest_sequence
                            .is_some_and(|prev| reply.sequence <= prev)
                        {
                            return Err(invalid());
                        }
                        self.last_guest_sequence = Some(reply.sequence);
                        if host_req.token != inv_token
                            || host_req.operation() != HostOperation::Call
                        {
                            return Err(invalid());
                        }
                        let call_result = self
                            .handle_host_call(host_req, ctx, business_deadline)
                            .await;
                        let host_reply = Frame {
                            session: request.session.clone(),
                            sequence: reply.sequence,
                            body: Some(Body::HostResult(call_result.into())),
                        };
                        timeout(
                            Duration::from_secs(30),
                            oci::write_frame(&mut stream, &host_reply),
                        )
                        .await
                        .map_err(|_| ActrError::TimedOut)?
                        .map_err(|_| invalid())?;
                    }
                    _ => return Err(invalid()),
                }
            }
        }
        .await;
        match exchange_result {
            Ok(guest_result) => {
                self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
                self.connection = Some(stream);
                guest_result
            }
            Err(_) => {
                self.connection = None;
                Err(uncertain("external OCI Guest did not confirm delivery"))
            }
        }
    }

    async fn handle_host_call(
        &self,
        request: HostRequest,
        ctx: &impl actr_framework::Context,
        business_deadline: actr_framework::ReplyDeadline,
    ) -> ActrResult<Vec<u8>> {
        if request.payload.len() > HOST_CALL_BODY_LIMIT {
            return Err(ActrError::PermissionDenied(
                "OCI request exceeds the egress payload limit".into(),
            ));
        }
        let grant = self
            .dependencies
            .get(&request.alias)
            .ok_or_else(|| ActrError::PermissionDenied("unauthorized OCI dependency".into()))?;
        if grant.target == self.service
            || grant.target.realm != self.service.realm
            || !grant.routes.contains(&request.route)
        {
            return Err(ActrError::PermissionDenied(
                "unauthorized OCI dependency route".into(),
            ));
        }
        let remaining = business_deadline
            .saturating_duration_since(actr_framework::ReplyDeadline::now())
            .min(HOST_CALL_MAX_TIMEOUT);
        let requested = if request.timeout_ms > 0 {
            Duration::from_millis(request.timeout_ms as u64)
        } else {
            HOST_CALL_MAX_TIMEOUT
        };
        let timeout_ms = i64::try_from(remaining.min(requested).as_millis())
            .unwrap_or(i64::MAX)
            .max(1);
        let response = ctx
            .call_raw(
                &grant.target,
                &request.route,
                bytes::Bytes::from(request.payload),
                timeout_ms,
            )
            .await?;
        if response.len() > HOST_CALL_RESPONSE_LIMIT {
            return Err(ActrError::PermissionDenied(
                "OCI Actr response exceeds its limit".into(),
            ));
        }
        Ok(response.to_vec())
    }

    async fn invoke(
        &mut self,
        kind: InvocationKind,
        envelope: Option<RpcEnvelope>,
        caller: ActrId,
        measured: Option<([u8; 32], u64)>,
    ) -> ActrResult<Vec<u8>> {
        let request_id = envelope
            .as_ref()
            .map_or_else(|| self.sequence.to_string(), |e| e.request_id.clone());
        let expects_response = envelope
            .as_ref()
            .is_none_or(|e| e.direction != Some(Direction::Tell as i32));
        let frame = Body::Invoke(Invocation {
            kind: kind as i32,
            caller: Some(caller),
            envelope,
            token: Uuid::new_v4().as_bytes().to_vec(),
            request_id: request_id.clone(),
            expects_response,
            observation: None,
            measured_channel: measured.map(|(id, _)| id.to_vec()).unwrap_or_default(),
            measured_until_ms: measured.map_or(0, |(_, until)| until),
        });
        match self.exchange(frame).await {
            Ok(Body::InvokeResult(reply)) if reply.outcome.is_some() => reply.into_actr_result(),
            _ => {
                self.connection = None;
                if kind == InvocationKind::Dispatch {
                    Err(ActrError::DeliveryUncertain {
                        operation_id: request_id,
                        cause: "external OCI Guest did not confirm delivery".into(),
                    })
                } else {
                    Err(invalid())
                }
            }
        }
    }
    async fn exchange(&mut self, body: Body) -> ActrResult<Body> {
        let mut stream = self
            .connection
            .take()
            .ok_or_else(|| ActrError::Unavailable("external OCI Guest is closed".into()))?;
        let request = Frame {
            session: self.token.clone(),
            sequence: self.sequence,
            body: Some(body),
        };
        let reply = timeout(Duration::from_secs(30), async {
            oci::write_frame(&mut stream, &request).await?;
            oci::read_frame(&mut stream).await
        })
        .await
        .map_err(|_| ActrError::TimedOut)?
        .map_err(|_| invalid())?;
        if reply.session != request.session || reply.sequence != request.sequence {
            return Err(invalid());
        }
        let result = reply.body.ok_or_else(invalid)?;
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
        self.connection = Some(stream);
        Ok(result)
    }
}

#[cfg(test)]
#[path = "external_tests.rs"]
mod tests;
