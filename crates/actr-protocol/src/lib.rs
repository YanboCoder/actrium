#![allow(deprecated)]
//! # Actr Protocol, Types, and URI Parsing
//!
//! This crate contains the unified protocol definitions for the Actr framework.
//! Its primary role is to provide the raw, generated Protobuf types and essential,
//! stateless utilities for handling those types (e.g., ID and URI formatting).
//!
//! The optional `oci-ipc` feature adds versioned OCI Guest messages and frame I/O.

/// Current schema version emitted by [`SignalingEnvelope`] writers.
pub const SIGNALING_ENVELOPE_VERSION: u32 = 2;

// Include generated protobuf code from prost
pub mod generated {
    pub mod actr {
        include!(concat!(env!("OUT_DIR"), "/actr.rs"));
    }
    pub mod signaling {
        include!(concat!(env!("OUT_DIR"), "/signaling.rs"));
    }
    pub mod webrtc {
        include!(concat!(env!("OUT_DIR"), "/webrtc.rs"));
    }
}

// Re-export all generated types at the crate root for convenience
pub use generated::actr::*;
pub use generated::signaling::*;
pub use generated::webrtc::*;

// Stateless, self-contained extensions and utilities
pub mod actr_ext;
pub mod actr_key_proof;
pub mod authority;
pub mod error;
pub mod message;
pub mod name;
#[cfg(feature = "oci-ipc")]
pub mod oci;
pub mod realm_management;
pub mod realm_membership;
pub mod realm_profile;
pub mod signed_json;
pub mod transport_control;
pub mod turn;
pub mod uri;

// Re-export key utilities for convenience
pub use actr_ext::*;
pub use authority::*;
pub use error::*;
pub use message::RpcRequest;
pub use name::*;

// Re-export prost and prost_types for downstream crates
// This ensures a single source of truth for protobuf dependencies
pub use prost;
pub use prost_types;

#[cfg(feature = "uniffi")]
uniffi::setup_scaffolding!();
