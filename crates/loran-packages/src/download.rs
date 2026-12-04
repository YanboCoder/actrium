use std::{
    fs::File,
    io,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Waker},
};

use axum::body::Bytes;
use futures_util::Stream;
use tokio::{sync::OwnedSemaphorePermit, task::JoinHandle, time::Instant};
use tokio_util::io::ReaderStream;

use crate::{PACKAGE_TRANSFER_IDLE_TIMEOUT, PACKAGE_TRANSFER_TIMEOUT};

pub(crate) struct Download {
    state: Arc<Mutex<State>>,
    watchdog: JoinHandle<()>,
}

struct State {
    active: Option<Active>,
    expired: bool,
    waker: Option<Waker>,
}

struct Active {
    reader: ReaderStream<tokio::fs::File>,
    _permit: OwnedSemaphorePermit,
    idle_until: Instant,
    total_until: Instant,
}

impl Active {
    fn deadline(&self) -> Instant {
        self.idle_until.min(self.total_until)
    }
}

impl Download {
    pub(crate) fn new(file: File, permit: OwnedSemaphorePermit) -> Self {
        let now = Instant::now();
        let state = Arc::new(Mutex::new(State {
            active: Some(Active {
                reader: ReaderStream::new(tokio::fs::File::from_std(file)),
                _permit: permit,
                idle_until: now + PACKAGE_TRANSFER_IDLE_TIMEOUT,
                total_until: now + PACKAGE_TRANSFER_TIMEOUT,
            }),
            expired: false,
            waker: None,
        }));
        // Hyper may stop polling a response body while its connection is
        // backpressured. Expire the snapshot and permit independently.
        let watchdog = tokio::spawn(watch(Arc::downgrade(&state)));
        Self { state, watchdog }
    }
}

impl Stream for Download {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut state = self.state.lock().expect("download state lock poisoned");
        if std::mem::take(&mut state.expired) {
            return Poll::Ready(Some(Err(timed_out())));
        }
        state.waker = Some(cx.waker().clone());
        let Some(active) = state.active.as_mut() else {
            state.waker = None;
            return Poll::Ready(None);
        };
        let now = Instant::now();
        if active.deadline() <= now {
            state.active = None;
            state.waker = None;
            return Poll::Ready(Some(Err(timed_out())));
        }
        let result = Pin::new(&mut active.reader).poll_next(cx);
        match &result {
            Poll::Ready(Some(Ok(chunk))) if !chunk.is_empty() => {
                active.idle_until = now + PACKAGE_TRANSFER_IDLE_TIMEOUT;
            }
            Poll::Ready(None | Some(Err(_))) => {
                state.active = None;
                state.waker = None;
            }
            _ => {}
        }
        result
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.watchdog.abort();
    }
}

async fn watch(state: Weak<Mutex<State>>) {
    loop {
        let deadline = {
            let Some(state) = state.upgrade() else { return };
            let mut state = state.lock().expect("download state lock poisoned");
            let Some(active) = state.active.as_ref() else {
                return;
            };
            let deadline = active.deadline();
            if deadline <= Instant::now() {
                state.active = None;
                state.expired = true;
                let waker = state.waker.take();
                drop(state);
                if let Some(waker) = waker {
                    waker.wake();
                }
                return;
            }
            deadline
        };
        tokio::time::sleep_until(deadline).await;
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Package download timed out.")
}
