use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actr_protocol::oci as wire;
use actr_protocol::{ActrError, ActrId, ActrResult, DataChunk};
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::sync::mpsc;

use crate::MaybeSendBoxFuture;

use super::{Port, disconnected, protocol_error};

type Callback =
    Arc<dyn Fn(DataChunk, ActrId) -> MaybeSendBoxFuture<'static, ActrResult<()>> + Sync + Send>;

#[derive(Default)]
pub(super) struct Callbacks {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next: u64,
    callbacks: HashMap<String, Entry>,
    draining: HashMap<u64, (String, Callback)>,
}

struct Entry {
    id: u64,
    callback: Option<Callback>,
    pending: Option<Registration>,
}

struct Registration {
    invocation: u64,
    sent: bool,
}

pub(super) struct Pending<'a> {
    callbacks: &'a Callbacks,
    stream_id: &'a str,
    id: u64,
    finished: bool,
}

impl Callbacks {
    pub(super) fn reserve<'a>(
        &'a self,
        stream_id: &'a str,
        invocation: u64,
        callback: Callback,
    ) -> ActrResult<Pending<'a>> {
        if !wire::valid_stream_id(stream_id) {
            return Err(ActrError::InvalidArgument("invalid OCI stream ID".into()));
        }
        let mut state = self.state.lock().unwrap();
        if state.callbacks.contains_key(stream_id) {
            return Err(ActrError::InvalidArgument(
                "OCI stream is already registered".into(),
            ));
        }
        if state.callbacks.len() + state.draining.len() >= wire::MAX_STREAMS {
            return Err(ActrError::Unavailable(
                "OCI stream registration limit reached".into(),
            ));
        }
        let id = state.next.checked_add(1).ok_or_else(disconnected)?;
        state.next = id;
        state.callbacks.insert(
            stream_id.into(),
            Entry {
                id,
                callback: Some(callback),
                pending: Some(Registration {
                    invocation,
                    sent: false,
                }),
            },
        );
        Ok(Pending {
            callbacks: self,
            stream_id,
            id,
            finished: false,
        })
    }

    pub(super) fn unregister_id(
        &self,
        stream_id: &str,
        invocation: u64,
    ) -> ActrResult<Option<u64>> {
        let state = self.state.lock().unwrap();
        let Some(entry) = state.callbacks.get(stream_id) else {
            return Ok(None);
        };
        if let Some(pending) = &entry.pending {
            if pending.invocation != invocation {
                return Ok(None);
            }
            if entry.callback.is_some() {
                return Err(ActrError::Unavailable(
                    "OCI stream registration is still pending".into(),
                ));
            }
        }
        Ok(Some(entry.id))
    }

    pub(super) fn abandoned_id(&self, stream_id: &str, invocation: u64) -> Option<u64> {
        let state = self.state.lock().unwrap();
        let entry = state.callbacks.get(stream_id)?;
        (entry.callback.is_none()
            && entry
                .pending
                .as_ref()
                .is_some_and(|pending| pending.invocation == invocation))
        .then_some(entry.id)
    }

    pub(super) fn abandon_pending(&self, invocation: u64) -> Vec<(String, u64)> {
        let mut abandoned = Vec::new();
        self.state
            .lock()
            .unwrap()
            .callbacks
            .retain(|stream_id, entry| {
                let Some(pending) = entry
                    .pending
                    .as_ref()
                    .filter(|pending| pending.invocation == invocation)
                else {
                    return true;
                };
                if !pending.sent {
                    return false;
                }
                entry.callback = None;
                abandoned.push((stream_id.clone(), entry.id));
                true
            });
        abandoned
    }

    pub(super) fn begin_drain(&self, stream_id: String, id: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.remove(&stream_id, id)
            && let Some(callback) = entry.callback
        {
            state.draining.insert(id, (stream_id, callback));
        }
    }

    pub(super) fn finish_drain(&self, stream_id: &str, id: u64) {
        let mut state = self.state.lock().unwrap();
        // An empty registry queue can drain before the unregister reply.
        state.remove(stream_id, id);
        if state
            .draining
            .get(&id)
            .is_some_and(|(name, _)| name == stream_id)
        {
            state.draining.remove(&id);
        }
    }

    fn get(&self, stream_id: &str, id: u64) -> Option<Callback> {
        let state = self.state.lock().unwrap();
        state
            .callbacks
            .get(stream_id)
            .filter(|entry| entry.id == id)
            .and_then(|entry| entry.callback.clone())
            .or_else(|| {
                let (name, callback) = state.draining.get(&id)?;
                (name == stream_id).then(|| Arc::clone(callback))
            })
    }
}

impl State {
    fn remove(&mut self, stream_id: &str, id: u64) -> Option<Entry> {
        if self
            .callbacks
            .get(stream_id)
            .is_some_and(|entry| entry.id == id)
        {
            self.callbacks.remove(stream_id)
        } else {
            None
        }
    }
}

impl Pending<'_> {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn mark_sent(&self) {
        let mut state = self.callbacks.state.lock().unwrap();
        if let Some(entry) = state.callbacks.get_mut(self.stream_id)
            && entry.id == self.id
            && let Some(pending) = &mut entry.pending
        {
            pending.sent = true;
        }
    }

    pub(super) fn finish(mut self, registered: bool) {
        self.finished = true;
        if registered {
            let mut state = self.callbacks.state.lock().unwrap();
            if let Some(entry) = state.callbacks.get_mut(self.stream_id)
                && entry.id == self.id
            {
                entry.pending = None;
            }
        } else {
            self.callbacks
                .state
                .lock()
                .unwrap()
                .remove(self.stream_id, self.id);
        }
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut state = self.callbacks.state.lock().unwrap();
        let Some(entry) = state.callbacks.get_mut(self.stream_id) else {
            return;
        };
        if entry.id != self.id {
            return;
        }
        if entry.pending.as_ref().is_some_and(|pending| pending.sent) {
            // Host registration may already exist even though this future never received its reply.
            entry.callback = None;
        } else {
            state.callbacks.remove(self.stream_id);
        }
    }
}

pub(super) async fn deliver(
    port: &Port,
    mut incoming: mpsc::Receiver<(u64, wire::StreamDelivery)>,
) -> ActrResult<()> {
    let mut callbacks = FuturesUnordered::new();
    loop {
        tokio::select! {
            delivery = incoming.recv(), if callbacks.len() < wire::MAX_STREAM_DELIVERIES => {
                let (sequence, delivery) = delivery.ok_or_else(disconnected)?;
                let chunk = delivery.chunk.ok_or_else(protocol_error)?;
                let sender = delivery.sender.ok_or_else(protocol_error)?;
                let callback = port.streams.get(&chunk.stream_id, delivery.subscription);
                // Hyper waits for each callback before delivering the next
                // chunk for the same subscription.
                callbacks.push(async move {
                    let result = match callback {
                        Some(callback) => callback(chunk, sender).await.map(|()| Vec::new()),
                        None => Err(ActrError::NotFound("OCI stream subscription is closed".into())),
                    };
                    (sequence, result)
                });
            }
            Some((sequence, outcome)) = callbacks.next(), if !callbacks.is_empty() => {
                port.send(sequence, wire::Body::StreamResult(outcome.into())).await?;
            }
        }
    }
}
