//! Realm Management Module
//!
//! Realms hosted by this instance: lifecycle, membership and connection
//! access control.

// Submodules
pub mod acl;
pub mod changes;
pub mod domain;
pub mod error;
pub mod issuer_key;
pub mod management;
pub mod membership;
pub mod model;
pub mod open_service;
pub mod profile;
pub mod turn_secret;
pub mod validation;

// Public API exports
pub use acl::ActrAcl;
pub use actr_protocol::realm_profile::{MembershipMode, RealmPolicy};
pub use domain::RealmDomain;
pub use error::RealmError;
pub use issuer_key::{IssuerKeyState, RealmIssuerKey};
pub use model::{Realm, RealmStatus};
pub use profile::{PackageRelease, RealmPackageReleaseRecord, RealmProfileRecord};
pub use turn_secret::realm_turn_secret;
pub use validation::RealmValidationError;

/// Deadline for the package verifier subprocess to download, verify, and probe a selection.
pub const PACKAGE_VERIFICATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
