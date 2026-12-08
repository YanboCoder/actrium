//! Unified handle for wire-layer components.
//!
//! Provides a single access interface for wire implementations such as
//! WebSocket and WebRTC.

use super::lane::{DataLane, RtcPortState};
use super::websocket_connection::WebSocketConnection;
use actr_web_common::{ConnType, PayloadType, WebError, WebResult};
use dashmap::DashMap;
use futures::channel::mpsc;
use parking_lot::Mutex;
use std::sync::Arc;

/// WebRTC connection created by the DOM side.
///
/// The Service Worker stores a `MessagePort` reference while the actual
/// `PeerConnection` lives in the DOM.
#[derive(Clone)]
pub struct WebRtcConnection {
    /// Peer ID.
    peer_id: String,
    /// Identity of the physical DOM connection owning this port.
    connection_id: Option<String>,

    /// `MessagePort` for the DataChannel, transferred from the DOM side.
    /// Once the DOM establishes the P2P connection, it sends this port to the SW.
    datachannel_port: Option<Arc<web_sys::MessagePort>>,

    /// Connection state.
    actr_channel: Arc<RtcPortState>,

    /// DataLane cache keyed by `PayloadType` to avoid rebuilding lanes.
    lane_cache: Arc<DashMap<PayloadType, DataLane>>,
    relayed: Arc<Mutex<Option<bool>>>,
}

impl WebRtcConnection {
    /// Create a new WebRTC connection handle in the disconnected state.
    pub fn new(peer_id: String) -> Self {
        Self {
            peer_id,
            connection_id: None,
            datachannel_port: None,
            actr_channel: Arc::new(RtcPortState::default()),
            lane_cache: Arc::new(DashMap::new()),
            relayed: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn set_connection_id(&mut self, connection_id: String) {
        self.connection_id = Some(connection_id);
    }

    pub(crate) fn connection_id(&self) -> Option<&str> {
        self.connection_id.as_deref()
    }

    /// Install only a port authenticated on this physical DataChannel.
    pub(crate) fn set_verified_port(
        &mut self,
        port: web_sys::MessagePort,
        context: actr_relay_security::VerifiedActrChannel,
    ) {
        self.datachannel_port = Some(Arc::new(port));
        *self.actr_channel.verified.lock() = Some(context);
        self.set_reachable(true);
    }

    #[cfg(test)]
    pub(crate) fn set_verified_port_for_test(&mut self, port: web_sys::MessagePort) {
        use actr_relay_security::{ActrChannelClaims, VerifiedActrChannel};
        self.set_verified_port(
            port,
            VerifiedActrChannel {
                channel_id: "test-channel".into(),
                transcript_digest: [1; 32],
                peer_claims: ActrChannelClaims {
                    realm: "test@example.com".into(),
                    actr_id: self.peer_id.clone(),
                    actr_type: "test/Peer@1.0.0".into(),
                    member: "member".into(),
                    client_key: "client".into(),
                    role: "editor".into(),
                    actr_public_key: [2; 32],
                    noise_public_key: [3; 32],
                    actr_credential_digest: [4; 32],
                    policy_digest: [5; 32],
                    actr_state_digest: [6; 32],
                    issuer: "test@example.com".into(),
                    provider: "test".into(),
                    audience: actr_relay_security::ACTR_CHANNEL_AUDIENCE.into(),
                    expires_at: u64::MAX,
                    runtime_instance_id: "peer-runtime".into(),
                },
                peer_actr_public_key: [2; 32],
                local_runtime_instance_id: "local-runtime".into(),
                peer_runtime_instance_id: "peer-runtime".into(),
                expires_at: u64::MAX,
            },
        );
    }

    pub async fn connect(&self) -> WebResult<()> {
        if self.is_connected() {
            Ok(())
        } else {
            Err(WebError::Transport(
                "WebRTC Actr channel is unverified".into(),
            ))
        }
    }

    pub fn is_connected(&self) -> bool {
        self.actr_channel.is_sendable()
    }

    pub(crate) fn set_reachable(&self, reachable: bool) {
        self.actr_channel
            .reachable
            .store(reachable, std::sync::atomic::Ordering::Release);
    }

    /// Get or create a cached `DataLane`.
    ///
    /// WebRTC on the SW side is bridged into the DOM through `MessagePort`:
    ///   SW `DataLane::PostMessage` -> `MessagePort` -> DOM -> `RtcDataChannel`
    ///
    /// The caching strategy matches `WebSocketConnection::get_lane`.
    pub async fn get_lane(&self, payload_type: PayloadType) -> WebResult<DataLane> {
        if !self.is_connected() {
            return Err(WebError::Transport("WebRTC connection is not ready".into()));
        }
        // 1. Check the cache.
        if let Some(lane) = self.lane_cache.get(&payload_type) {
            log::trace!(
                "[WebRtcConnection] Reusing cached lane: peer={} type={:?}",
                self.peer_id,
                payload_type
            );
            return Ok(lane.clone());
        }

        // 2. A datachannel port is required to create a lane.
        let port = self.datachannel_port.as_ref().ok_or_else(|| {
            WebError::Transport("WebRTC connection not ready (no MessagePort)".to_string())
        })?;

        log::debug!(
            "[WebRtcConnection] Creating PostMessage lane: peer={} type={:?}",
            self.peer_id,
            payload_type
        );

        // 3. Build `DataLane::PostMessage` directly.
        //
        // Send path: SW -> datachannel_port.postMessage() -> DOM bridge -> RtcDataChannel.send()
        // Receive path: DOM bridge -> SW handle_fast_path (without this lane's rx)
        //
        // The rx channel stays empty because receiving is handled via `handle_fast_path`.
        let (_tx, rx) = mpsc::unbounded();
        let lane = DataLane::PostMessage {
            port: Arc::clone(port),
            payload_type,
            rx: Arc::new(Mutex::new(rx)),
            failure_notifier: None,
            actr_channel: Some(self.actr_channel.clone()),
        };

        // 4. Cache the lane.
        self.lane_cache.insert(payload_type, lane.clone());

        log::info!(
            "[WebRtcConnection] DataLane created: peer={} type={:?}",
            self.peer_id,
            payload_type
        );

        Ok(lane)
    }

    pub(crate) fn revoke_verified_port(&self) {
        self.actr_channel.verified.lock().take();
        self.set_reachable(false);
        if let Some(port) = &self.datachannel_port {
            port.close();
        }
        self.lane_cache.clear();
    }

    pub async fn close(&self) -> WebResult<()> {
        self.revoke_verified_port();
        Ok(())
    }

    /// Get the peer ID.
    pub fn peer_id(&self) -> &str {
        &self.peer_id
    }

    pub fn set_network_path(&self, relayed: Option<bool>) {
        *self.relayed.lock() = relayed;
    }

    fn priority(&self) -> u8 {
        if *self.relayed.lock() == Some(false) {
            2
        } else {
            0
        }
    }
}

impl std::fmt::Debug for WebRtcConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebRtcConnection")
            .field("peer_id", &self.peer_id)
            .field("connected", &self.is_connected())
            .finish()
    }
}

/// Unified handle for wire-layer components.
///
/// # Design
/// - Uses enum dispatch instead of trait objects to avoid virtual dispatch cost
/// - Provides a uniform interface over different wire implementations
/// - Supports connection priority ordering (`WebRTC` > `WebSocket`)
#[derive(Clone, Debug)]
pub enum WireHandle {
    /// WebSocket connection handle.
    WebSocket(WebSocketConnection),

    /// WebRTC connection handle.
    WebRTC(WebRtcConnection),

    /// One worker-local peer session on the shared outbound WSS.
    Relay(RelayConnection),
}

#[derive(Clone)]
pub struct RelayConnection {
    send: Arc<js_sys::Function>,
    connected: Arc<Mutex<bool>>,
}
impl std::fmt::Debug for RelayConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConnection")
            .field("connected", &*self.connected.lock())
            .finish()
    }
}
impl RelayConnection {
    pub fn new(send: js_sys::Function) -> Self {
        Self {
            send: Arc::new(send),
            connected: Arc::new(Mutex::new(true)),
        }
    }
    async fn get_lane(&self, payload_type: PayloadType) -> WebResult<DataLane> {
        if payload_type == PayloadType::MediaRtp {
            return Err(WebError::Transport("Native media requires WebRTC".into()));
        }
        Ok(DataLane::Relay {
            send: self.send.clone(),
            connected: self.connected.clone(),
            payload_type,
        })
    }
}

impl WireHandle {
    pub(crate) fn same_connection(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Relay(left), Self::Relay(right)) => {
                Arc::ptr_eq(&left.connected, &right.connected)
            }
            (Self::WebRTC(left), Self::WebRTC(right)) => {
                Arc::ptr_eq(&left.actr_channel, &right.actr_channel)
            }
            (Self::WebSocket(left), Self::WebSocket(right)) => left.same_connection(right),
            _ => false,
        }
    }
    /// Get the connection type.
    #[inline]
    pub fn conn_type(&self) -> ConnType {
        match self {
            WireHandle::WebSocket(_) => ConnType::WebSocket,
            WireHandle::Relay(_) => ConnType::WebSocket,
            WireHandle::WebRTC(_) => ConnType::WebRTC,
        }
    }

    /// Get the connection type name.
    #[inline]
    pub fn connection_type(&self) -> &'static str {
        match self {
            WireHandle::WebSocket(_) => "WebSocket",
            WireHandle::Relay(_) => "WSSRelay",
            WireHandle::WebRTC(_) => "WebRTC",
        }
    }

    /// Connection priority, where higher values mean higher priority.
    #[inline]
    pub fn priority(&self) -> u8 {
        match self {
            WireHandle::WebSocket(_) => 0,
            WireHandle::WebRTC(rtc) => rtc.priority(),
            WireHandle::Relay(_) => 1,
        }
    }

    /// Connect.
    #[inline]
    pub async fn connect(&self) -> WebResult<()> {
        match self {
            WireHandle::WebSocket(ws) => ws.connect().await,
            WireHandle::WebRTC(rtc) => rtc.connect().await,
            WireHandle::Relay(relay) if *relay.connected.lock() => Ok(()),
            WireHandle::Relay(_) => Err(WebError::Transport("Relay channel closed".into())),
        }
    }

    /// Check whether the connection is ready.
    #[inline]
    pub fn is_connected(&self) -> bool {
        match self {
            WireHandle::WebSocket(ws) => ws.is_connected(),
            WireHandle::WebRTC(rtc) => rtc.is_connected(),
            WireHandle::Relay(relay) => *relay.connected.lock(),
        }
    }

    /// Close the connection.
    #[inline]
    pub async fn close(&self) -> WebResult<()> {
        match self {
            WireHandle::WebSocket(ws) => ws.close().await,
            WireHandle::WebRTC(rtc) => rtc.close().await,
            WireHandle::Relay(relay) => {
                *relay.connected.lock() = false;
                Ok(())
            }
        }
    }

    /// Get or create a cached `DataLane`.
    #[inline]
    pub async fn get_lane(&self, payload_type: PayloadType) -> WebResult<DataLane> {
        match self {
            WireHandle::WebSocket(ws) => ws.get_lane(payload_type).await,
            WireHandle::WebRTC(rtc) => rtc.get_lane(payload_type).await,
            WireHandle::Relay(relay) => relay.get_lane(payload_type).await,
        }
    }

    /// Cast to a WebRTC connection if possible.
    #[inline]
    pub fn as_webrtc(&self) -> Option<&WebRtcConnection> {
        match self {
            WireHandle::WebRTC(rtc) => Some(rtc),
            _ => None,
        }
    }

    /// Cast to a mutable WebRTC connection if possible.
    #[inline]
    pub fn as_webrtc_mut(&mut self) -> Option<&mut WebRtcConnection> {
        match self {
            WireHandle::WebRTC(rtc) => Some(rtc),
            _ => None,
        }
    }

    /// Cast to a WebSocket connection if possible.
    #[inline]
    pub fn as_websocket(&self) -> Option<&WebSocketConnection> {
        match self {
            WireHandle::WebSocket(ws) => Some(ws),
            _ => None,
        }
    }
}

/// Wire connection state.
#[derive(Debug, Clone)]
pub enum WireStatus {
    /// Connecting.
    Connecting,

    /// Ready.
    Ready(WireHandle),

    /// Failed.
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    // ===== WebRtcConnection tests =====

    #[test]
    fn test_webrtc_connection_new() {
        let conn = WebRtcConnection::new("peer-abc".to_string());
        assert_eq!(conn.peer_id(), "peer-abc");
        assert!(!conn.is_connected());
        assert!(conn.datachannel_port.is_none());
    }

    #[test]
    fn test_webrtc_connection_peer_id() {
        let conn = WebRtcConnection::new("peer-123".to_string());
        assert_eq!(conn.peer_id(), "peer-123");
    }

    #[test]
    fn test_webrtc_connection_initial_state() {
        let conn = WebRtcConnection::new("peer-test".to_string());
        assert!(!conn.is_connected());

        assert!(conn.actr_channel.verified.lock().is_none());
    }

    #[wasm_bindgen_test]
    async fn test_webrtc_connection_connect_before_port_set() {
        let conn = WebRtcConnection::new("peer-456".to_string());

        let result = conn.connect().await;
        assert!(result.is_err());

        if let Err(e) = result {
            match e {
                WebError::Transport(msg) => {
                    assert!(msg.contains("unverified"));
                }
                _ => panic!("Expected Transport error"),
            }
        }
    }

    #[wasm_bindgen_test]
    async fn test_webrtc_connection_close() {
        let conn = WebRtcConnection::new("peer-789".to_string());

        let result = conn.close().await;
        assert!(result.is_ok());
        assert!(!conn.is_connected());
    }

    #[test]
    fn test_webrtc_connection_clone() {
        let conn1 = WebRtcConnection::new("peer-clone".to_string());
        let conn2 = conn1.clone();

        assert_eq!(conn1.peer_id(), conn2.peer_id());
        assert!(Arc::ptr_eq(&conn1.actr_channel, &conn2.actr_channel));
    }

    #[test]
    fn test_webrtc_connection_debug() {
        let conn = WebRtcConnection::new("peer-debug".to_string());
        let debug_str = format!("{:?}", conn);

        assert!(debug_str.contains("WebRtcConnection"));
        assert!(debug_str.contains("peer-debug"));
        assert!(debug_str.contains("connected"));
    }

    // ===== WireHandle tests =====

    #[test]
    fn test_wire_handle_websocket_conn_type() {
        let ws = WebSocketConnection::new("ws://test.com");
        let handle = WireHandle::WebSocket(ws);

        assert_eq!(handle.conn_type(), ConnType::WebSocket);
        assert_eq!(handle.connection_type(), "WebSocket");
    }

    #[test]
    fn test_wire_handle_webrtc_conn_type() {
        let rtc = WebRtcConnection::new("peer-test".to_string());
        let handle = WireHandle::WebRTC(rtc);

        assert_eq!(handle.conn_type(), ConnType::WebRTC);
        assert_eq!(handle.connection_type(), "WebRTC");
    }

    #[test]
    fn test_wire_handle_priority() {
        let ws = WebSocketConnection::new("ws://test.com");
        let ws_handle = WireHandle::WebSocket(ws);

        let rtc = WebRtcConnection::new("peer-test".to_string());
        let rtc_handle = WireHandle::WebRTC(rtc);

        assert_eq!(ws_handle.priority(), 0);
        assert_eq!(rtc_handle.priority(), 0);
        rtc_handle
            .as_webrtc()
            .unwrap()
            .set_network_path(Some(false));
        assert_eq!(rtc_handle.priority(), 2);
        assert!(rtc_handle.priority() > ws_handle.priority());
        rtc_handle.as_webrtc().unwrap().set_network_path(Some(true));
        assert!(1 > rtc_handle.priority());
    }

    #[test]
    fn test_wire_handle_as_webrtc() {
        let rtc = WebRtcConnection::new("peer-123".to_string());
        let handle = WireHandle::WebRTC(rtc);

        let rtc_ref = handle.as_webrtc();
        assert!(rtc_ref.is_some());
        assert_eq!(rtc_ref.unwrap().peer_id(), "peer-123");

        // WebSocket should not cast to WebRTC.
        let ws = WebSocketConnection::new("ws://test.com");
        let ws_handle = WireHandle::WebSocket(ws);
        assert!(ws_handle.as_webrtc().is_none());
    }

    #[test]
    fn test_wire_handle_as_websocket() {
        let ws = WebSocketConnection::new("ws://example.com");
        let handle = WireHandle::WebSocket(ws);

        let ws_ref = handle.as_websocket();
        assert!(ws_ref.is_some());
        assert_eq!(ws_ref.unwrap().url(), "ws://example.com");

        // WebRTC should not cast to WebSocket.
        let rtc = WebRtcConnection::new("peer-456".to_string());
        let rtc_handle = WireHandle::WebRTC(rtc);
        assert!(rtc_handle.as_websocket().is_none());
    }

    #[test]
    fn test_wire_handle_as_webrtc_mut() {
        let rtc = WebRtcConnection::new("peer-mut".to_string());
        let mut handle = WireHandle::WebRTC(rtc);

        let rtc_mut = handle.as_webrtc_mut();
        assert!(rtc_mut.is_some());
    }

    #[wasm_bindgen_test]
    async fn test_wire_handle_is_connected_websocket() {
        let ws = WebSocketConnection::new("ws://test.com");
        let handle = WireHandle::WebSocket(ws);

        assert!(!handle.is_connected());

        handle.connect().await.unwrap();
        assert!(handle.is_connected());
    }

    #[test]
    fn test_wire_handle_is_connected_webrtc() {
        let rtc = WebRtcConnection::new("peer-test".to_string());
        let handle = WireHandle::WebRTC(rtc);

        assert!(!handle.is_connected());
    }

    #[test]
    fn test_wire_handle_clone() {
        let ws = WebSocketConnection::new("ws://clone.com");
        let handle1 = WireHandle::WebSocket(ws);
        let handle2 = handle1.clone();

        match (&handle1, &handle2) {
            (WireHandle::WebSocket(ws1), WireHandle::WebSocket(ws2)) => {
                assert_eq!(ws1.url(), ws2.url());
            }
            _ => panic!("Expected WebSocket handles"),
        }
    }

    #[test]
    fn test_wire_handle_debug() {
        let ws = WebSocketConnection::new("ws://debug.com");
        let handle = WireHandle::WebSocket(ws);

        let debug_str = format!("{:?}", handle);
        assert!(debug_str.contains("WebSocket"));
    }

    // ===== WireStatus tests =====

    #[test]
    fn test_wire_status_connecting() {
        let status = WireStatus::Connecting;
        let debug_str = format!("{:?}", status);
        assert!(debug_str.contains("Connecting"));
    }

    #[test]
    fn test_wire_status_ready() {
        let ws = WebSocketConnection::new("ws://test.com");
        let handle = WireHandle::WebSocket(ws);
        let status = WireStatus::Ready(handle);

        match status {
            WireStatus::Ready(h) => {
                assert_eq!(h.conn_type(), ConnType::WebSocket);
            }
            _ => panic!("Expected Ready status"),
        }
    }

    #[test]
    fn test_wire_status_failed() {
        let status = WireStatus::Failed;
        let debug_str = format!("{:?}", status);
        assert!(debug_str.contains("Failed"));
    }

    #[test]
    fn test_wire_status_clone() {
        let status1 = WireStatus::Connecting;
        let status2 = status1.clone();

        match (status1, status2) {
            (WireStatus::Connecting, WireStatus::Connecting) => {}
            _ => panic!("Expected both to be Connecting"),
        }
    }

    #[test]
    fn test_wire_status_all_variants() {
        let ws = WebSocketConnection::new("ws://test.com");
        let handle = WireHandle::WebSocket(ws);

        let _connecting = WireStatus::Connecting;
        let _ready = WireStatus::Ready(handle);
        let _failed = WireStatus::Failed;

        // Verify that every variant can be constructed.
    }

    // ===== Integration tests =====

    #[wasm_bindgen_test]
    async fn test_wire_handle_lifecycle_websocket() {
        let ws = WebSocketConnection::new("ws://lifecycle.com");
        let handle = WireHandle::WebSocket(ws);

        // Initially disconnected.
        assert!(!handle.is_connected());

        // Connect.
        handle.connect().await.unwrap();
        assert!(handle.is_connected());

        // Close.
        handle.close().await.unwrap();
        assert!(!handle.is_connected());
    }

    #[test]
    fn test_wire_handle_type_checks() {
        let ws = WebSocketConnection::new("ws://test.com");
        let ws_handle = WireHandle::WebSocket(ws);

        let rtc = WebRtcConnection::new("peer-test".to_string());
        let rtc_handle = WireHandle::WebRTC(rtc);

        // WebSocket test.
        assert!(ws_handle.as_websocket().is_some());
        assert!(ws_handle.as_webrtc().is_none());
        assert_eq!(ws_handle.connection_type(), "WebSocket");

        // WebRTC test.
        assert!(rtc_handle.as_webrtc().is_some());
        assert!(rtc_handle.as_websocket().is_none());
        assert_eq!(rtc_handle.connection_type(), "WebRTC");
    }
}
