//! libactr - UniFFI bindings for the Actr framework
//!
//! This crate provides FFI bindings for the actr framework using Mozilla UniFFI.
//!
//! ## Architecture
//!
//! The actr framework uses complex Rust features (generics, traits, async) that don't map
//! directly to UniFFI. This crate provides a "facade" layer that:
//!
//! 1. Exposes runtime wrappers and network lifecycle handles to UniFFI consumers
//! 2. Keeps callback interfaces for guest authoring APIs
//! 3. Exposes simplified APIs for creating and managing actrs

mod context;
mod error;
mod lifecycle;
mod log_callback;
mod logger;
mod opus;
mod realm_membership;
mod runtime;
mod session;
mod types;
mod workload;

pub use error::*;
pub use lifecycle::*;
pub use log_callback::*;
pub use opus::*;
pub use realm_membership::*;
pub use runtime::*;
pub use session::*;
pub use types::*;
pub use workload::*;

// Generate UniFFI scaffolding
uniffi::setup_scaffolding!();
