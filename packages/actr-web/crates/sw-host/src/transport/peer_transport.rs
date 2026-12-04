//! Cross-destination transport manager.
//!
//! Manages transports for multiple destinations and exposes a unified send API.

use super::dest_transport::DestTransport;
use super::handover::HandoverBook;
use super::wire_builder::WireBuilder;
use actr_web_common::{Dest, PayloadType, WebResult};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use std::sync::Arc;

/// Per-destination transport state.
///
/// Uses an Either-like model for connection lifecycle management:
/// - `Connecting`: connection creation is in progress and others must wait
/// - `Connected`: a ready `DestTransport` is available
enum DestState {
    /// Connection creation is in progress.
    Connecting(Arc<futures::channel::oneshot::Receiver<Arc<DestTransport>>>),

    /// A ready transport is available.
    Connected(Arc<DestTransport>),
}

/// Cross-destination transport manager.
///
/// Responsibilities:
/// - Manage one `DestTransport` per destination
/// - Lazily create transports on demand
/// - Expose a unified send API
/// - Support pluggable connection factories
/// - Prevent duplicate creation with `DashMap` and `oneshot`
pub struct PeerTransport {
    pub(crate) handover: Arc<HandoverBook>,
    /// Local ID.
    local_id: String,

    /// Mapping from `Dest` to `DestState`.
    transports: Arc<DashMap<Dest, DestState>>,

    /// Wire builder.
    wire_builder: Arc<dyn WireBuilder>,
}

impl PeerTransport {
    /// Create a new `PeerTransport`.
    ///
    /// # Parameters
    /// - `local_id`: local actr ID or identifier
    /// - `wire_builder`: asynchronously creates wire handles for a destination
    pub fn new(local_id: String, wire_builder: Arc<dyn WireBuilder>) -> Self {
        Self {
            handover: Arc::new(HandoverBook::default()),
            local_id,
            transports: Arc::new(DashMap::new()),
            wire_builder,
        }
    }

    /// Get or create the `DestTransport` for a destination.
    ///
    /// # Parameters
    /// - `dest`: target destination
    ///
    /// # Returns
    /// - Shared `Arc<DestTransport>` for that destination
    ///
    /// # State machine
    /// Uses `DashMap` plus `oneshot` to avoid duplicate connection attempts:
    /// 1. If `Connected`, return the transport
    /// 2. If `Connecting`, wait until completion
    /// 3. If missing, insert `Connecting`, create it, then promote to `Connected`
    pub async fn get_or_create_transport(&self, dest: &Dest) -> WebResult<Arc<DestTransport>> {
        loop {
            // 1. Fast path: reuse the established transport if present.
            if let Some(entry) = self.transports.get(dest) {
                match entry.value() {
                    DestState::Connected(transport) => {
                        log::debug!("[PeerTransport] Reusing existing DestTransport: {:?}", dest);
                        return Ok(Arc::clone(transport));
                    }
                    DestState::Connecting(_rx) => {
                        log::debug!("[PeerTransport] Waiting for ongoing connection: {:?}", dest);
                        drop(entry);

                        // A oneshot receiver can only be consumed once, so wait for
                        // the state machine to publish `Connected` in the map.
                        gloo_timers::future::TimeoutFuture::new(10).await;
                        continue;
                    }
                }
            }

            // 2. Slow path: publish `Connecting` only if the slot is still vacant.
            let (tx, rx) = futures::channel::oneshot::channel();
            match self.transports.entry(dest.clone()) {
                Entry::Occupied(entry) => {
                    drop(entry);
                    gloo_timers::future::TimeoutFuture::new(10).await;
                    continue;
                }
                Entry::Vacant(entry) => {
                    log::info!("[PeerTransport] Creating new connection for: {:?}", dest);
                    entry.insert(DestState::Connecting(Arc::new(rx)));
                }
            }

            // 3. This caller owns creation for the now-reserved slot.
            let result = async {
                let connections = self.wire_builder.create_connections(dest).await?;

                // Zero initial connections are allowed. `WireBuilder` may only trigger
                // asynchronous connection creation, such as asking the DOM to create P2P.
                // The real `WireHandle` can be injected later, and `DestTransport`
                // waits on `ReadyWatcher` in its event-driven send loop.
                log::info!(
                    "[PeerTransport] Creating DestTransport: {:?} ({} initial connections)",
                    dest,
                    connections.len()
                );

                let mut transport = DestTransport::new(dest.clone(), connections).await?;
                transport.set_handover(self.handover.clone());
                Ok(Arc::new(transport))
            }
            .await;

            match result {
                Ok(transport) => {
                    log::info!("[PeerTransport] Connection established: {:?}", dest);
                    self.transports
                        .insert(dest.clone(), DestState::Connected(Arc::clone(&transport)));
                    tx.send(Arc::clone(&transport)).ok();
                    return Ok(transport);
                }
                Err(e) => {
                    log::error!("[PeerTransport] Connection failed: {:?}: {}", dest, e);
                    self.transports.remove(dest);
                    drop(tx);
                    return Err(e);
                }
            }
        }
    }

    /// Send a message to a destination.
    ///
    /// # Parameters
    /// - `dest`: target destination
    /// - `payload_type`: payload type
    /// - `data`: payload bytes
    pub async fn send(&self, dest: &Dest, payload_type: PayloadType, data: &[u8]) -> WebResult<()> {
        log::debug!(
            "[PeerTransport] Sending to {:?}: type={:?}, size={}",
            dest,
            payload_type,
            data.len()
        );

        // Get or create the transport.
        let transport = self.get_or_create_transport(dest).await?;

        // Send through the destination transport.
        transport.send(payload_type, data).await
    }

    /// Close the `DestTransport` for a destination.
    ///
    /// # Parameters
    /// - `dest`: target destination
    pub async fn close_transport(&self, dest: &Dest) -> WebResult<()> {
        if let Some((_, state)) = self.transports.remove(dest) {
            match state {
                DestState::Connected(transport) => {
                    log::info!("[PeerTransport] Closing DestTransport: {:?}", dest);
                    transport.close().await?;
                }
                DestState::Connecting(_) => {
                    log::debug!("[PeerTransport] Removed Connecting state for: {:?}", dest);
                }
            }
        }

        Ok(())
    }

    /// Close all destination transports.
    pub async fn close_all(&self) -> WebResult<()> {
        log::info!(
            "[PeerTransport] Closing all DestTransports (count: {})",
            self.transports.len()
        );

        let dests: Vec<Dest> = self
            .transports
            .iter()
            .map(|entry| entry.key().clone())
            .collect();

        for dest in dests {
            if let Err(e) = self.close_transport(&dest).await {
                log::warn!(
                    "[PeerTransport] Failed to close DestTransport {:?}: {}",
                    dest,
                    e
                );
            }
        }

        Ok(())
    }

    /// Get the number of managed destinations.
    pub fn dest_count(&self) -> usize {
        self.transports.len()
    }

    /// Get the local ID.
    #[inline]
    pub fn local_id(&self) -> &str {
        &self.local_id
    }

    /// List all tracked destinations.
    pub fn list_dests(&self) -> Vec<Dest> {
        self.transports
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Check whether a connection exists for the specified destination.
    pub fn has_dest(&self, dest: &Dest) -> bool {
        self.transports.contains_key(dest)
    }

    pub fn existing_transport(&self, dest: &Dest) -> Option<Arc<DestTransport>> {
        self.transports
            .get(dest)
            .and_then(|entry| match entry.value() {
                DestState::Connected(transport) => Some(transport.clone()),
                _ => None,
            })
    }

    /// Inject a new connection into the WirePool for a destination.
    ///
    /// Used after the DOM establishes P2P and passes in a dedicated `MessagePort`:
    /// 1. The `datachannel_open` event fires
    /// 2. The SW receives the transferred `MessagePort`
    /// 3. It builds `WebRtcConnection -> WireHandle::WebRTC`
    /// 4. This method injects it into the destination's `WirePool`
    /// 5. `WirePool` notifies `ReadyWatcher`, waking the `DestTransport` send loop
    ///
    /// If the destination's `DestTransport` does not exist yet, an empty one is created automatically.
    pub async fn inject_connection(
        &self,
        dest: &Dest,
        wire_handle: super::wire_handle::WireHandle,
    ) -> WebResult<()> {
        let transport = self.get_or_create_transport(dest).await?;
        // Replace any stale ready handle immediately so the next send cannot
        // race on an orphaned MessagePort after a DOM-side rebind.
        transport.wire_pool().reconnect(wire_handle);
        log::info!("[PeerTransport] Injected connection into {:?}", dest);
        Ok(())
    }
}

impl Drop for PeerTransport {
    fn drop(&mut self) {
        log::debug!("[PeerTransport] Dropped");
        // Note: asynchronous cleanup still requires the caller to invoke `close_all()`.
    }
}
