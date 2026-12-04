//! Actr Web Common Library
//!
//! Shared code used by both the Service Worker runtime and the DOM runtime.
//! Includes common types, error definitions, and message protocols.

pub mod actr_key;
pub mod backoff;
pub mod error;
pub mod events;
pub mod issuer_client;
pub mod transport;
pub mod types;
pub mod wire;
pub mod zero_copy;

pub use actr_key::{ACTR_SIGNING_KEY_STORAGE_KEY, WebActrKey};
pub use backoff::ExponentialBackoff;
pub use error::{WebError, WebResult};
pub use events::{
    ConnType, ControlMessage, CreateP2PRequest, ErrorCategory, ErrorContext, ErrorReport,
    ErrorSeverity, P2PReadyEvent,
};
pub use issuer_client::{RenewError, WebIssuerClient};
pub use transport::{ConnectionState, ConnectionStrategy, Dest, ForwardMessage, TransportStats};
pub use types::{MessageFormat, PayloadType};
