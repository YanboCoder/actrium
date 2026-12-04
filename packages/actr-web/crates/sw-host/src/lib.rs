//! Actr Service Worker Runtime
//!
//! Actr runtime for the Service Worker side. It is responsible for:
//! - The State Path: mailbox, scheduler, and actr execution
//! - The WebSocket lane for server communication
//! - The PostMessage lane for DOM communication
//! - Stream control through the OpenStream/CloseStream control plane

pub mod actr_ref;
pub mod context;
mod dependency_aliases;
pub mod error_handler;
pub mod guest_bridge;
pub mod inbound;
pub mod lifecycle;
pub mod outbound;
pub mod package;
pub mod runtime;
pub mod system;
pub mod trace;
pub mod transport;
pub mod web_context; // Web-specific Context trait
pub mod workload;
pub use actr_framework::Workload;
pub use actr_platform_web::WebPlatformProvider;

pub use actr_mailbox_web::{
    IndexedDbMailbox, Mailbox, MailboxStats, MessagePriority, MessageRecord,
};
pub use actr_ref::ActrRef;
pub use actr_web_common::{
    ConnType, ConnectionState, ConnectionStrategy, Dest, ErrorCategory, ErrorContext, ErrorReport,
    ErrorSeverity, MessageFormat, PayloadType, TransportStats, WebError, WebResult,
};
pub use context::RuntimeContext;
pub use error_handler::{
    ErrorCallback, ErrorStats, SwErrorHandler, get_global_error_handler, init_global_error_handler,
};
pub use guest_bridge::{
    host_call_async, host_call_raw_async, host_discover_async, host_get_caller_id,
    host_get_request_id, host_get_self_id, host_log_message, host_resolve_dependency,
    host_tell_async, install_dependency_lock, register_guest_workload,
};
pub use inbound::{InboundPacketDispatcher, MailboxMessageHandler, MailboxProcessor};
pub use lifecycle::SwLifecycleManager;
pub use outbound::{Gate, HostGate, PeerGate};
pub use runtime::{
    handle_dom_control, handle_dom_fast_path, handle_dom_webrtc_event, handle_relay_data,
    handle_relay_record, init_global, prepare_relay_connection, register_client,
    register_datachannel_port, register_relay_connection, register_workload, relay_channel_closed,
    relay_connection_info, relay_peer_identity, start_relay_handshake, unregister_client,
};
pub use system::System;
pub use transport::{
    DataLane, DestTransport, PeerTransport, PostMessageLaneBuilder, SwTransport,
    WebSocketLaneBuilder, WebWireBuilder, WireBuilder, WireHandle, WirePool,
};
pub use web_context::RuntimeBridge; // Re-export RuntimeBridge trait
pub use web_context::WebContext;
pub use workload::{ServiceHandlerFn, WasmWorkload}; // Re-export WebContext trait

// Re-export actr_protocol so downstream crates don't need a direct dependency
pub use actr_protocol;

#[cfg(test)]
mod tests {
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);
}
