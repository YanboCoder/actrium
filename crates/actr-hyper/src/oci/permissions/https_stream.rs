//! Host-owned SSE connections, scoped to an OCI Actr and its authenticated caller.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actr_config::OciHttpsGrant;
use actr_pack::egress::HttpsPermission;
use actr_protocol::oci::HttpsStreamBatch;
use actr_protocol::{ActrError, ActrId, ActrResult};
use bytes::Bytes;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use tokio::sync::{
    Semaphore,
    mpsc::{self, Receiver, Sender, error::TryRecvError},
    oneshot,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::egress::{EgressPermit, send_https};
use crate::timer;
use crate::workload::InvocationContext;

use super::denied;

pub(super) const STREAM_LIFETIME: Duration = Duration::from_secs(300);
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const OUTCOME_RETENTION: Duration = Duration::from_secs(30);
const MAX_STREAMS: usize = 8;
// Bound unread responses and error records independently of running requests.
const MAX_HANDLES: usize = 32;
const CHUNK_BYTES: usize = 32 * 1024;
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;

pub(in crate::oci) struct HttpsStreams {
    entries: Arc<Mutex<HashMap<String, Stream>>>,
    slots: Arc<Semaphore>,
    #[cfg(test)]
    fixture: Option<Arc<crate::egress::HttpsFixture>>,
    disconnect: CancellationToken,
}

struct Stream {
    caller: ActrId,
    owner: ActrId,
    access: Arc<StreamAccess>,
    reader: Option<StreamReader>,
    retained_until: Option<Instant>,
}

struct StreamReader {
    activation: Option<(Instant, oneshot::Sender<()>)>,
    chunks: Receiver<Bytes>,
    previous: Option<HttpsStreamBatch>,
    next_cursor: u64,
}

pub(in crate::oci) struct StreamAccess {
    abort: CancellationToken,
    disconnect: CancellationToken,
    revocation: CancellationToken,
    deadline: Instant,
    progress: Mutex<TransferProgress>,
}

#[derive(Default)]
struct TransferProgress {
    dispatch_id: Option<String>,
    outcome: Option<ActrResult<()>>,
    access_lost: Option<ActrError>,
}

impl StreamAccess {
    fn prepare_dispatch(&self, may_have_side_effects: bool) -> ActrResult<Option<String>> {
        let operation_id = may_have_side_effects.then(|| uuid::Uuid::new_v4().to_string());
        let mut progress = self.progress.lock().unwrap();
        self.check_locked(&mut progress)?;
        progress.dispatch_id.clone_from(&operation_id);
        Ok(operation_id)
    }

    pub(in crate::oci) fn check(&self) -> ActrResult<()> {
        self.check_locked(&mut self.progress.lock().unwrap())
    }

    fn check_locked(&self, progress: &mut TransferProgress) -> ActrResult<()> {
        if self.disconnect.is_cancelled() || self.abort.is_cancelled() {
            return Err(denied("HTTPS stream handle is unavailable"));
        }
        let (cause, error) = if self.revocation.is_cancelled() {
            (
                "HTTPS stream grant was revoked",
                denied("HTTPS stream grant is inactive"),
            )
        } else if Instant::now() >= self.deadline {
            ("HTTPS stream expired", ActrError::TimedOut)
        } else {
            return Ok(());
        };

        if let Some(recorded) = &progress.access_lost {
            return Err(recorded.clone());
        }
        if let Some(Err(recorded)) = &progress.outcome {
            return Err(recorded.clone());
        }
        let error = match &progress.dispatch_id {
            Some(operation_id) => ActrError::DeliveryUncertain {
                operation_id: operation_id.clone(),
                // HTTP EOF alone cannot tell the Guest the application outcome.
                cause: if progress.outcome.is_some() {
                    format!("{cause} after the HTTP response completed")
                } else {
                    cause.into()
                },
            },
            None if progress.outcome.is_some() => return Err(error),
            None => error,
        };
        progress.access_lost = Some(error.clone());
        Err(error)
    }

    fn finish(&self, outcome: ActrResult<()>) {
        self.progress.lock().unwrap().outcome.get_or_insert(outcome);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.access.abort.cancel();
    }
}

impl HttpsStreams {
    pub(in crate::oci) fn new(disconnect: CancellationToken) -> Self {
        Self {
            entries: Arc::default(),
            slots: Arc::new(Semaphore::new(MAX_STREAMS)),
            #[cfg(test)]
            fixture: None,
            disconnect,
        }
    }

    pub(super) fn open(
        &self,
        invocation: &InvocationContext,
        rule: HttpsPermission,
        headers: HeaderMap,
        permit: EgressPermit,
        body: Vec<u8>,
    ) -> ActrResult<String> {
        let caller = invocation
            .caller_id
            .clone()
            .ok_or_else(|| denied("HTTPS streams require an authenticated caller"))?;
        if !body.is_empty() && matches!(rule.method.as_str(), "GET" | "HEAD") {
            return Err(denied("HTTPS request body violates its scope"));
        }
        let now = Instant::now();
        let deadline = permit.expires_at.min(now + STREAM_LIFETIME);
        if self.disconnect.is_cancelled() || permit.revocation.is_cancelled() || now >= deadline {
            return Err(denied("HTTPS stream grant is inactive"));
        }
        let activation_deadline = deadline.min(now + ACTIVATION_TIMEOUT);
        let mut entries = self.entries.lock().unwrap();
        if entries.len() >= MAX_HANDLES {
            return Err(denied("HTTPS stream handle limit"));
        }
        let slot = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| denied("HTTPS stream concurrency limit"))?;
        let handle = uuid::Uuid::new_v4().to_string();
        let access = Arc::new(StreamAccess {
            abort: CancellationToken::new(),
            disconnect: self.disconnect.clone(),
            revocation: permit.revocation,
            deadline,
            progress: Mutex::default(),
        });
        let (start, activated) = oneshot::channel();
        let (sender, chunks) = mpsc::channel(4);
        entries.insert(
            handle.clone(),
            Stream {
                caller,
                owner: invocation.self_id.clone(),
                access: Arc::clone(&access),
                reader: Some(StreamReader {
                    activation: Some((activation_deadline, start)),
                    chunks,
                    previous: None,
                    next_cursor: 0,
                }),
                retained_until: None,
            },
        );
        #[cfg(test)]
        let fixture = self.fixture.clone();
        let entries = Arc::downgrade(&self.entries);
        let worker_handle = handle.clone();
        tokio::spawn(async move {
            // The first valid read proves that the caller received the handle.
            let activated = tokio::select! {
                biased;
                _ = access.abort.cancelled() => false,
                _ = access.disconnect.cancelled() => false,
                _ = access.revocation.cancelled() => false,
                ready = activated => ready.is_ok(),
                _ = timer::sleep_until(timer::ids::OCI_HTTPS_STREAM_ACTIVATION, activation_deadline) => false,
            };
            if activated {
                // The slot is released only after the transfer future (and
                // any response it owns) has been dropped.
                tokio::select! {
                    biased;
                    _ = access.abort.cancelled() => {},
                    _ = access.disconnect.cancelled() => {},
                    _ = access.revocation.cancelled() => {},
                    _ = timer::sleep_until(timer::ids::OCI_HTTPS_STREAM_LIFETIME, deadline) => {},
                    outcome = transfer(&access, rule, body, headers, &sender, #[cfg(test)] fixture.as_deref()) => {
                        access.finish(outcome);
                    },
                }
                drop(slot);
                let _ = access.check();
                drop(sender);
                tokio::select! {
                    biased;
                    _ = access.abort.cancelled() => {},
                    _ = access.disconnect.cancelled() => {},
                    _ = access.revocation.cancelled() => {},
                    _ = timer::sleep_until(timer::ids::OCI_HTTPS_STREAM_LIFETIME, deadline) => {},
                }
            } else {
                drop(body);
                drop(slot);
            }

            let retained_until = entries
                .upgrade()
                .and_then(|entries| reclaim(&entries, &worker_handle, activated));
            if let Some(retained_until) = retained_until {
                tokio::select! {
                    _ = access.abort.cancelled() => {},
                    _ = access.disconnect.cancelled() => {},
                    _ = timer::sleep_until(timer::ids::OCI_HTTPS_STREAM_OUTCOME_RETENTION, retained_until) => {},
                }
                if let Some(entries) = entries.upgrade() {
                    entries.lock().unwrap().remove(&worker_handle);
                }
            }
        });
        Ok(handle)
    }

    pub(super) fn read(
        &self,
        invocation: &InvocationContext,
        handle: &str,
        cursor: u64,
    ) -> ActrResult<(HttpsStreamBatch, Arc<StreamAccess>)> {
        let mut entries = self.entries.lock().unwrap();
        let stream = entries
            .get_mut(handle)
            .filter(|stream| stream.owned_by(invocation))
            .filter(|stream| {
                stream
                    .retained_until
                    .is_none_or(|until| Instant::now() < until)
            })
            .ok_or_else(|| denied("HTTPS stream handle is unavailable"))?;
        stream.access.check()?;
        let reader = stream
            .reader
            .as_mut()
            .ok_or_else(|| denied("HTTPS stream handle is unavailable"))?;
        let batch = reader.read(&stream.access, cursor)?;
        Ok((batch, Arc::clone(&stream.access)))
    }

    pub(in crate::oci) fn close(
        &self,
        invocation: &InvocationContext,
        handle: &str,
    ) -> ActrResult<()> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(stream) = entries.get(handle) {
            if !stream.owned_by(invocation) {
                return Err(denied("HTTPS stream handle is unavailable"));
            }
            entries.remove(handle);
        }
        Ok(())
    }
}

fn reclaim(
    entries: &Mutex<HashMap<String, Stream>>,
    handle: &str,
    activated: bool,
) -> Option<Instant> {
    let mut entries = entries.lock().unwrap();
    if activated
        && let Some(stream) = entries.get_mut(handle)
        && stream.access.check().is_err()
        && !stream.access.abort.is_cancelled()
        && !stream.access.disconnect.is_cancelled()
        && {
            let progress = stream.access.progress.lock().unwrap();
            progress.access_lost.is_some() || matches!(progress.outcome, Some(Err(_)))
        }
    {
        let retained_until = Instant::now() + OUTCOME_RETENTION;
        stream.reader = None;
        stream.retained_until = Some(retained_until);
        return Some(retained_until);
    }
    entries.remove(handle);
    None
}

impl Stream {
    fn owned_by(&self, invocation: &InvocationContext) -> bool {
        self.owner == invocation.self_id && invocation.caller_id.as_ref() == Some(&self.caller)
    }
}

impl StreamReader {
    fn read(&mut self, access: &StreamAccess, cursor: u64) -> ActrResult<HttpsStreamBatch> {
        if let Some(previous) = &self.previous {
            if previous.next_cursor - 1 == cursor {
                return Ok(previous.clone());
            }
            if previous.finished {
                return Err(denied("HTTPS stream is finished"));
            }
        }
        if cursor != self.next_cursor {
            return Err(denied("HTTPS stream cursor is invalid"));
        }
        if let Some((deadline, _)) = &self.activation
            && Instant::now() >= *deadline
        {
            return Err(denied("HTTPS stream activation expired"));
        }
        if let Some((_, start)) = self.activation.take()
            && start.send(()).is_err()
        {
            return Err(denied("HTTPS stream activation expired"));
        }
        let (data, finished) = match self.chunks.try_recv() {
            Ok(data) => (data, false),
            Err(TryRecvError::Empty) => {
                return Ok(HttpsStreamBatch {
                    data: Bytes::new(),
                    next_cursor: cursor,
                    finished: false,
                });
            }
            Err(TryRecvError::Disconnected) => {
                if let Some(Err(error)) = &access.progress.lock().unwrap().outcome {
                    return Err(error.clone());
                }
                (Bytes::new(), true)
            }
        };
        self.next_cursor += 1;
        let batch = HttpsStreamBatch {
            data,
            next_cursor: self.next_cursor,
            finished,
        };
        self.previous = Some(batch.clone());
        Ok(batch)
    }
}

pub(super) fn headers(rule: &HttpsPermission, grant: &OciHttpsGrant) -> ActrResult<HeaderMap> {
    if rule.bearer != grant.bearer_token_env.is_some() {
        return Err(denied(
            "HTTPS credential binding does not match the signed terminal",
        ));
    }
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(name) = &grant.bearer_token_env {
        let token =
            std::env::var(name).map_err(|_| denied("HTTPS bearer credential is unavailable"))?;
        if token.is_empty() || token.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(denied("HTTPS bearer credential is invalid"));
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| denied("HTTPS bearer credential is invalid"))?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    Ok(headers)
}

async fn transfer(
    access: &StreamAccess,
    rule: HttpsPermission,
    body: Vec<u8>,
    headers: HeaderMap,
    sender: &Sender<Bytes>,
    #[cfg(test)] fixture: Option<&crate::egress::HttpsFixture>,
) -> ActrResult<()> {
    let mut response = timer::timeout(
        timer::ids::OCI_HTTPS_STREAM_HEADERS,
        CONNECT_TIMEOUT,
        send_https(
            &rule,
            body,
            |may_have_side_effects| access.prepare_dispatch(may_have_side_effects),
            Some(headers),
            #[cfg(test)]
            fixture,
        ),
    )
    .await
    .map_err(|_| stream_error(access, "HTTPS stream response headers timed out"))??;
    if !response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        })
    {
        return Err(stream_error(
            access,
            "HTTPS stream response did not use SSE",
        ));
    }
    let mut remaining = MAX_STREAM_BYTES;
    while let Some(mut chunk) = timer::timeout(
        timer::ids::OCI_HTTPS_STREAM_UPSTREAM_IDLE,
        IDLE_TIMEOUT,
        response.chunk(),
    )
    .await
    .map_err(|_| stream_error(access, "HTTPS stream read timed out"))?
    .map_err(|_| stream_error(access, "HTTPS stream read failed"))?
    {
        remaining = remaining
            .checked_sub(chunk.len())
            .ok_or_else(|| stream_error(access, "HTTPS stream exceeds its byte limit"))?;
        while !chunk.is_empty() {
            let next = chunk.split_to(CHUNK_BYTES.min(chunk.len()));
            timer::timeout(
                timer::ids::OCI_HTTPS_STREAM_CONSUMER_IDLE,
                IDLE_TIMEOUT,
                sender.send(Bytes::copy_from_slice(&next)),
            )
            .await
            .map_err(|_| stream_error(access, "HTTPS stream consumer timed out"))?
            .map_err(|_| stream_error(access, "HTTPS stream closed"))?;
        }
    }
    Ok(())
}

fn stream_error(access: &StreamAccess, message: &str) -> ActrError {
    match &access.progress.lock().unwrap().dispatch_id {
        Some(operation_id) => ActrError::DeliveryUncertain {
            operation_id: operation_id.clone(),
            cause: message.into(),
        },
        None => denied(message),
    }
}

#[cfg(test)]
#[path = "https_stream_tests.rs"]
mod tests;
