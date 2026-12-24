//! Rootless OCI process and image management on Linux x86_64 and aarch64.

mod gc;
mod image;
mod runtime;
mod supervisor;

pub use gc::gc;
pub use runtime::doctor;
pub use supervisor::supervisor_main;

mod permissions;
pub(crate) use permissions::https_stream;
mod streams;
mod workload;
pub(crate) use workload::{Admission, OciWorkload, Status};

#[cfg(feature = "external-oci")]
mod external;
#[cfg(feature = "external-oci")]
pub use external::{ExternalDependencyGrant, ExternalGuest};
#[cfg(feature = "external-oci")]
mod session;
#[cfg(feature = "external-oci")]
pub use session::{SessionGate, exact_acl};
