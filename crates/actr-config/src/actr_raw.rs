//! Hyper runtime configuration structures - direct TOML mapping for actr.toml
//!
//! `RuntimeRawConfig` maps the flat-section layout of `actr.toml`, which contains
//! deployment, signaling, and observability settings.

use crate::error::Result;
use crate::raw::{
    RawDeploymentConfig, RawDiscoveryConfig, RawIssuerEndpointConfig, RawObservabilityConfig,
    RawSignalingConfig, RawStorageConfig, RawWebRtcConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::Path;
use std::str::FromStr;

/// Direct mapping of actr.toml (runtime configuration, no package info)
///
/// Unlike `ManifestRawConfig` which has `[system.signaling]`, `RuntimeRawConfig` uses
/// flat section names: `[signaling]`, `[deployment]`, etc.
///
/// ```toml
/// edition = 1
///
/// [signaling]
/// url = "ws://localhost:8081/signaling/ws"
///
/// [deployment]
/// realm = "k7m2q9xh@example.com"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeRawConfig {
    /// Config file format version
    #[serde(default = "default_edition")]
    pub edition: u32,

    /// Signaling server connection
    #[serde(default)]
    pub signaling: RawSignalingConfig,

    /// Issuer endpoint
    #[serde(default)]
    pub issuer_endpoint: RawIssuerEndpointConfig,

    /// Verifier from the accepted, signature-checked Realm Profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<actr_protocol::verifier::VerifierBinding>,

    /// Deployment parameters (realm, etc.)
    #[serde(default)]
    pub deployment: RawDeploymentConfig,

    /// Service discovery settings
    #[serde(default)]
    pub discovery: RawDiscoveryConfig,

    /// WebRTC transport configuration
    #[serde(default)]
    pub webrtc: RawWebRtcConfig,

    /// Reject obsolete peer-listener settings with migration advice.
    #[serde(default, deserialize_with = "crate::raw::reject_peer_websocket")]
    pub(crate) websocket: Option<()>,

    /// Observability (logging, tracing)
    #[serde(default)]
    pub observability: RawObservabilityConfig,

    /// Storage constraints (mailbox etc.)
    #[serde(default)]
    pub storage: RawStorageConfig,

    /// Service capabilities (for signaling load balancing)
    #[serde(default)]
    pub capabilities: Option<RawCapabilitiesConfig>,

    /// Access control list (raw TOML value, parsed later)
    #[serde(default)]
    pub acl: Option<toml::Value>,

    /// Script commands (dev-time only)
    #[serde(default)]
    pub scripts: HashMap<String, String>,

    /// Path to the workload package (.actr file)
    ///
    /// When specified, the runtime can automatically load the workload package
    /// without requiring explicit path arguments. Supports both absolute and
    /// relative paths (relative to the config file directory).
    ///
    /// Example:
    /// ```toml
    /// [package]
    /// path = "dist/service.actr"
    /// ```
    #[serde(default)]
    pub package: Option<RawPackagePathConfig>,

    /// Trust anchors for verifying `.actr` package signatures. One entry =
    /// a single provider; multiple entries = auto-chained (first match wins).
    ///
    /// Example:
    /// ```toml
    /// [[trust]]
    /// kind = "static"
    /// pubkey_file = "public-key.json"
    ///
    /// # or
    /// [[trust]]
    /// kind = "registry"
    /// endpoint = "http://issuer.example.com/issuer"
    /// ```
    #[serde(default)]
    pub trust: Vec<crate::config::TrustAnchor>,

    /// Web server configuration for `actr run --web`
    ///
    /// When specified, enables serving the actr as a web application.
    ///
    /// Example:
    /// ```toml
    /// [web]
    /// port = 5174
    /// host = "0.0.0.0"
    /// static_dir = "public"
    /// ```
    #[serde(default)]
    pub web: Option<RawWebConfig>,

    /// Hyper-layer settings (`[hyper]` section).
    ///
    /// Only the fields `actr run` consumes are mapped here. Actr storage uses a
    /// fixed hashed layout under `storage_root` (CWE-22 / CWE-73); the removed
    /// `storage_path_template` key is kept as a tombstone that errors explicitly.
    ///
    /// Example:
    /// ```toml
    /// [hyper]
    /// storage_root = "/var/lib/actr/storage"
    /// ```
    #[serde(default)]
    pub hyper: Option<RawHyperConfig>,

    /// Actrium v1 Service-host settings (`[actrium]` section).
    ///
    /// Presence makes `actr run` install the Attach server. Example:
    ///
    /// ```toml
    /// [actrium]
    /// front_package = "dist/front.actr"
    /// lease_duration_secs = 300
    /// heartbeat_interval_secs = 30
    /// grace_period_secs = 60
    /// ```
    #[serde(default)]
    pub actrium: Option<RawActriumConfig>,

    /// Packaged Service authorization for ordinary Actr traffic.
    /// The path is relative to this runtime configuration.
    /// ```toml
    /// [service_authorization]
    /// front_package = "dist/front.actr"
    /// ```
    #[serde(default)]
    pub service_authorization: Option<RawServiceAuthorization>,
}

/// Ordinary Service policy derived from the signed Front package.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawServiceAuthorization {
    pub front_package: std::path::PathBuf,
}

/// Actrium v1 Service-host settings.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RawActriumConfig {
    /// Front package whose Guest attaches to this Service. Resolved relative
    /// to the runtime config file.
    #[serde(default)]
    pub front_package: Option<std::path::PathBuf>,

    /// Attachment concurrency policy: `"concurrent"` (default) or `"exclusive"`.
    #[serde(default)]
    pub attachment_policy: Option<crate::config::ActriumAttachmentPolicy>,

    /// Maximum concurrent Active or Grace sessions under `"concurrent"`.
    #[serde(default)]
    pub max_active_sessions: Option<usize>,

    /// Lease duration granted by Attach.
    #[serde(default)]
    pub lease_duration_secs: Option<u64>,

    /// Caller heartbeat interval.
    #[serde(default)]
    pub heartbeat_interval_secs: Option<u64>,

    /// Grace period before an expired lease is reaped.
    #[serde(default)]
    pub grace_period_secs: Option<u64>,
}

/// Workload package path configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RawPackagePathConfig {
    /// Path to the .actr package file (relative to config dir or absolute)
    #[serde(default)]
    pub path: Option<std::path::PathBuf>,
}

/// Service capabilities declaration (reported to signaling for load balancing)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RawCapabilitiesConfig {
    /// Maximum concurrent request handling capacity
    #[serde(default)]
    pub max_concurrent_requests: Option<u32>,

    /// Supported version range (e.g., "1.0.0-2.0.0")
    #[serde(default)]
    pub version_range: Option<String>,

    /// Deployment region (e.g., "cn-beijing")
    #[serde(default)]
    pub region: Option<String>,

    /// Custom tags (key-value pairs)
    #[serde(default)]
    pub tags: Option<HashMap<String, String>>,
}

/// Instance configuration may contain credentials.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkloadValues(pub std::collections::BTreeMap<String, toml::Value>);

impl std::fmt::Debug for WorkloadValues {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WorkloadValues(<redacted>)")
    }
}

/// Hyper-layer settings (`[hyper]` section) consumed by `actr run`.
///
/// Actr storage uses a fixed hashed layout under `storage_root`
/// (`{storage_root}/actrs/v1/<sha256-hex>/store.sqlite3`); the actr identity
/// never contributes a path component (CWE-22 / CWE-73).
/// Keep embedded Host keys in sync with `actr_hyper::config::HyperSection`,
/// which is parsed separately after this strict schema.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RawHyperConfig {
    /// Runtime data directory consumed by the embedded Host.
    #[serde(default)]
    pub data_dir: Option<std::path::PathBuf>,

    /// Embedded Host trust configuration.
    #[serde(default)]
    pub trust: Option<toml::Table>,

    /// Enable the embedded Host membership controller.
    #[serde(default)]
    pub membership_controller_enabled: Option<bool>,

    /// Grace window in seconds before an ordinary signaling disconnect flips
    /// reachability health to `Unhealthy`.
    #[serde(default)]
    pub reachability_disconnect_grace_secs: Option<u64>,

    /// Filesystem root for per-actr storage. Relative paths resolve against the
    /// config file's directory; a leading `~` is expanded.
    #[serde(default)]
    pub storage_root: Option<std::path::PathBuf>,

    #[serde(default)]
    pub workload_config: WorkloadValues,

    /// Host-side grants for this package and Realm. Consumed by actr run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<actr_protocol::managed_egress::ManagedActrEgress>,

    /// Existing host directory exposed to a WASM workload at `/data`.
    /// Relative paths resolve against the config file's directory.
    #[serde(default)]
    pub wasi_data_dir: Option<std::path::PathBuf>,

    /// Maximum guest access to that directory. Defaults to read-write.
    #[serde(default)]
    pub wasi_data_access: crate::config::WasiDataAccess,

    /// Host ceiling for fuel per packaged Component invocation.
    #[serde(default)]
    pub wasm_max_fuel_per_invocation: Option<NonZeroU64>,

    /// Fuel spent between cooperative WASM yields within the total invocation budget.
    #[serde(default)]
    pub wasm_fuel_yield_interval: Option<NonZeroU64>,

    /// OCI execution settings supplied by the deployment.
    #[serde(default)]
    pub oci: Option<crate::OciRuntimeConfig>,

    /// Recognize the removed key so the parser can report its replacement.
    #[serde(default, rename = "storage_path_template")]
    pub removed_storage_path_template: Option<String>,
}

/// Web server configuration for `actr run --web`
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RawWebConfig {
    /// HTTP server port (default: 8080)
    #[serde(default = "default_web_port")]
    pub port: u16,

    /// HTTP server bind host (default: "0.0.0.0")
    #[serde(default = "default_web_host")]
    pub host: String,

    /// Directory to serve static files from (relative to config dir, default: "public")
    #[serde(default = "default_web_static_dir")]
    pub static_dir: String,

    /// URL path to the .actr package (served from static dir, e.g. "/packages/echo-server.actr")
    pub package_url: Option<String>,

    /// URL path to the shared runtime WASM (e.g. "/packages/actr_sw_host_bg.wasm")
    pub runtime_wasm_url: Option<String>,
}

fn default_web_port() -> u16 {
    8080
}

fn default_web_host() -> String {
    "0.0.0.0".to_string()
}

fn default_web_static_dir() -> String {
    "public".to_string()
}

fn default_edition() -> u32 {
    1
}

impl RuntimeRawConfig {
    /// Load actr runtime configuration from file
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let content = std::fs::read_to_string(path)?;
        content.parse()
    }
}

impl FromStr for RuntimeRawConfig {
    type Err = crate::error::ConfigError;

    fn from_str(s: &str) -> Result<Self> {
        toml::from_str(s).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_peer_listener_requires_migration() {
        let error = RuntimeRawConfig::from_str("edition = 1\n[websocket]\nlisten_port = 9001\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("delete the websocket section"), "{error}");
        assert!(RuntimeRawConfig::from_str("edition = 1\n").is_ok());
    }

    #[test]
    fn test_parse_minimal_actr_config() {
        let toml_content = r#"
edition = 1

[signaling]
url = "ws://localhost:8081/signaling/ws"

[deployment]
realm = "k7m2q9xh@example.com"
"#;
        let config = RuntimeRawConfig::from_str(toml_content).unwrap();
        assert_eq!(config.edition, 1);
        assert_eq!(
            config.signaling.url.as_deref(),
            Some("ws://localhost:8081/signaling/ws")
        );
        assert_eq!(
            config.deployment.realm.as_deref(),
            Some("k7m2q9xh@example.com")
        );
    }

    #[test]
    fn test_parse_full_actr_config() {
        let toml_content = r#"
edition = 1

[signaling]
url = "ws://localhost:8081/signaling/ws"

[issuer_endpoint]
url = "http://localhost:8081/issuer"

[deployment]
realm = "k7m2q9xh@example.com"
realm_client_key = "keys/realm-client.json"

[discovery]
visible = true

[webrtc]
force_relay = false
stun_urls = ["stun:localhost:3478"]
turn_urls = ["turn:localhost:3478"]

[observability]
filter_level = "info"
tracing_enabled = false

[capabilities]
max_concurrent_requests = 100
version_range = "1.0.0-2.0.0"
region = "cn-beijing"

[capabilities.tags]
env = "prod"
tier = "premium"

[acl]

[[acl.rules]]
permission = "allow"
type = "acme/EchoService@1.0.0"

[scripts]
dev = "cargo run"
test = "cargo test"
"#;
        let config = RuntimeRawConfig::from_str(toml_content).unwrap();
        assert_eq!(config.edition, 1);
        assert_eq!(
            config.issuer_endpoint.url.as_deref(),
            Some("http://localhost:8081/issuer")
        );
        assert_eq!(
            config.deployment.realm_client_key.as_deref(),
            Some(std::path::Path::new("keys/realm-client.json"))
        );
        assert_eq!(config.discovery.visible, Some(true));
        assert!(!config.webrtc.force_relay);
        assert_eq!(config.webrtc.stun_urls.len(), 1);
        assert_eq!(config.observability.filter_level.as_deref(), Some("info"));

        let caps = config.capabilities.unwrap();
        assert_eq!(caps.max_concurrent_requests, Some(100));
        assert_eq!(caps.region.as_deref(), Some("cn-beijing"));
        assert_eq!(
            caps.tags
                .as_ref()
                .and_then(|t| t.get("env"))
                .map(|s| s.as_str()),
            Some("prod")
        );

        assert!(config.acl.is_some());
        assert_eq!(
            config.scripts.get("dev").map(|s| s.as_str()),
            Some("cargo run")
        );
    }

    #[test]
    fn test_parse_empty_actr_config() {
        let toml_content = "edition = 1\n";
        let config = RuntimeRawConfig::from_str(toml_content).unwrap();
        assert_eq!(config.edition, 1);
        assert!(config.signaling.url.is_none());
        assert!(config.capabilities.is_none());
    }

    #[test]
    fn test_parse_actr_config_with_package_path() {
        let toml_content = r#"
edition = 1

[signaling]
url = "ws://localhost:8081/signaling/ws"

[deployment]
realm = "k7m2q9xh@example.com"

[package]
path = "dist/service.actr"
"#;
        let config = RuntimeRawConfig::from_str(toml_content).unwrap();
        assert_eq!(config.edition, 1);
        assert!(config.package.is_some());
        let package = config.package.unwrap();
        assert_eq!(
            package.path.as_ref().map(|p| p.to_str().unwrap()),
            Some("dist/service.actr")
        );
    }

    #[test]
    fn test_reject_runtime_hyper_data_dir() {
        let toml_content = r#"
edition = 1

[signaling]
url = "ws://localhost:8081/signaling/ws"

[deployment]
realm = "k7m2q9xh@example.com"

[storage]
hyper_data_dir = ".hyper"
"#;

        let error = RuntimeRawConfig::from_str(toml_content).unwrap_err();
        assert!(
            error.to_string().contains("unknown field `hyper_data_dir`"),
            "unexpected error: {error}"
        );
    }
}
