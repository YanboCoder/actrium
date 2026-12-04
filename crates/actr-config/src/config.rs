//! Final configuration structures - fully parsed and validated

use actr_protocol::{Acl, ActrType};
use std::collections::HashMap;
use std::path::PathBuf;
use url::Url;

/// Manifest configuration — parsed from `manifest.toml`.
///
/// Carries workload package metadata, proto exports, dependencies, ACL, and scripts.
/// Does **not** contain runtime fields like `signaling_url`, `realm`, or `issuer_endpoint`
/// — those belong to [`RuntimeConfig`] parsed from `actr.toml`.
#[derive(Debug, Clone)]
pub struct ManifestConfig {
    /// Package info
    pub package: PackageInfo,

    /// Exported proto files (contents loaded)
    pub exports: Vec<ProtoFile>,

    /// Service dependencies (expanded)
    pub dependencies: Vec<Dependency>,

    /// Access control list
    pub acl: Option<Acl>,

    /// Service tags (e.g., "latest", "stable", "v1.0")
    pub tags: Vec<String>,

    /// Script commands
    pub scripts: HashMap<String, String>,

    /// Final packaged binary configuration
    pub binary: Option<BinaryConfig>,

    /// Source build configuration
    pub build: Option<BuildConfig>,

    /// Directory containing `manifest.toml`
    pub config_dir: PathBuf,
}

/// Runtime configuration — parsed from `actr.toml`.
///
/// Carries all deployment and networking settings needed by the actr runtime.
/// Required fields (`signaling_url`, `realm`, `issuer_endpoint`) are **non-Option**;
/// the parser validates their presence before construction.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Package info (provided by caller, e.g. from the .actr package or lock file)
    pub package: PackageInfo,

    // ── Required runtime fields (non-Option) ──
    /// Signaling server URL (validated)
    pub signaling_url: Url,

    /// Owning Realm name `<realm_id>@<domain>`
    pub realm: String,

    /// Issuer HTTP endpoint
    pub issuer_endpoint: String,

    // ── Optional runtime fields ──
    /// Realm client key file (`actr realm join`) that signs the Issuer
    /// requests' `x-actr-client-proof`
    pub realm_client_key: Option<PathBuf>,

    /// Whether visible in service discovery
    pub visible_in_discovery: bool,

    /// Access control list
    pub acl: Option<Acl>,

    /// Mailbox database path
    ///
    /// - `Some(path)`: use persistent SQLite database
    /// - `None`: use in-memory mode (`:memory:`)
    pub mailbox_path: Option<PathBuf>,

    /// Script commands
    pub scripts: HashMap<String, String>,

    /// WebRTC configuration
    pub webrtc: WebRtcConfig,

    /// Observability configuration (logging + tracing)
    pub observability: ObservabilityConfig,

    /// Directory containing the source configuration file (`manifest.toml` or runtime `actr.toml`)
    ///
    /// Used for resolving relative paths and finding lock files
    pub config_dir: PathBuf,

    /// Trust anchors for verifying `.actr` package signatures.
    ///
    /// One entry means a single trust provider; multiple entries means an
    /// automatic fallback chain (first match wins). Consumed by the CLI /
    /// host layer to construct an `actr_hyper::TrustProvider`.
    pub trust: Vec<TrustAnchor>,

    /// Path to the workload package (.actr file)
    pub package_path: Option<PathBuf>,

    /// Web server configuration for `actr run --web`
    pub web: Option<WebConfig>,

    /// Filesystem root for per-actr storage, from the `[hyper]` section.
    ///
    /// Resolved to an absolute path against the config file's directory (with a
    /// leading `~` expanded) by the parser. `None` means the host uses its
    /// default (`<data_dir>/storage`). Actr storage uses a fixed hashed layout
    /// under this root (CWE-22 / CWE-73).
    pub storage_root: Option<PathBuf>,

    /// Absolute host directory exposed to a WASM workload at `/data`.
    pub wasi_data_dir: Option<PathBuf>,

    /// Maximum access the deployment permits for the WASI data directory.
    pub wasi_data_access: WasiDataAccess,

    /// OCI execution settings from the host runtime configuration.
    pub oci: Option<crate::OciRuntimeConfig>,

    /// Actrium v1 Service-host settings from the `[actrium]` section.
    ///
    /// When present, `actr run` installs the Attach server and accepts
    /// session Attaches from the configured Front package.
    pub actrium: Option<ActriumConfig>,
}

/// Actrium v1 Service-host settings.
///
/// v1 compatibility is exact: a Service accepts Attach from one Front
/// package. The Front package is verified with the same trust anchors as the
/// Service package, and all session metadata (Front Actr type, Guest digest,
/// routes, protocol fingerprint) is derived from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActriumConfig {
    /// Verified Front package whose Guest attaches to this Service.
    pub front_package: PathBuf,
    /// Exclusive lease duration granted by Attach.
    pub lease_duration: std::time::Duration,
    /// Caller heartbeat interval.
    pub heartbeat_interval: std::time::Duration,
    /// Grace period before an expired lease is reaped.
    pub grace_period: std::time::Duration,
}

impl ActriumConfig {
    pub const DEFAULT_LEASE_DURATION: std::time::Duration = std::time::Duration::from_secs(300);
    pub const DEFAULT_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
    pub const DEFAULT_GRACE_PERIOD: std::time::Duration = std::time::Duration::from_secs(60);
}

/// Access to a WASM workload's private data directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WasiDataAccess {
    ReadOnly,
    #[default]
    ReadWrite,
}

/// Trust anchor config — a single `[[trust]]` table in `actr.toml`.
///
/// Pure configuration data; the concrete `TrustProvider` instantiation
/// (resolving `pubkey_file` to bytes, wiring up `StaticTrust` / `RegistryTrust`
/// / `ChainTrust`) lives in the host crate so `actr-config` stays free of an
/// `actr-hyper` dependency.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrustAnchor {
    /// Pre-shared Ed25519 public key. Accepts any publisher.
    Static {
        /// Path to a JSON file containing `public_key` (base64-encoded 32-byte key).
        /// Resolved relative to the `actr.toml` directory during parsing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pubkey_file: Option<PathBuf>,
        /// Inline base64 Ed25519 public key (32 bytes). Overrides
        /// `pubkey_file` when both are present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pubkey_b64: Option<String>,
    },
    /// Look up publisher public keys from an Issuer HTTP endpoint.
    Registry {
        /// Issuer HTTP endpoint, e.g. `"http://localhost:8081/issuer"`.
        endpoint: String,
    },
}

/// Package info
#[derive(Debug, Clone)]
pub struct PackageInfo {
    /// Package name
    pub name: String,

    /// Actr type
    pub actr_type: ActrType,

    /// Description
    pub description: Option<String>,

    /// Author list
    pub authors: Vec<String>,

    /// License
    pub license: Option<String>,
}

/// Final packaged binary metadata
#[derive(Debug, Clone)]
pub struct BinaryConfig {
    /// Final artifact path on disk
    pub path: PathBuf,

    /// Target triple of the packaged artifact.
    pub target: Option<String>,

    /// Filename of the exported Proto published by a Component.
    pub rpc_contract: Option<String>,
}

/// Build tool kind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildTool {
    Cargo,
}

/// Cargo artifact kind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildArtifact {
    Lib,
    Bin,
}

/// Cargo profile kind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildProfile {
    Dev,
    Release,
}

/// Source build configuration
#[derive(Debug, Clone)]
pub struct BuildConfig {
    pub tool: BuildTool,
    pub manifest_path: PathBuf,
    pub artifact: BuildArtifact,
    pub target: Option<String>,
    pub profile: BuildProfile,
    pub features: Vec<String>,
    pub no_default_features: bool,
    pub post_build: Vec<String>,
}

/// Parsed proto file (file level)
#[derive(Debug, Clone)]
pub struct ProtoFile {
    /// File path (absolute)
    pub path: PathBuf,

    /// File content
    pub content: String,
}

/// Expanded dependency
#[derive(Debug, Clone)]
pub struct Dependency {
    /// Dependency alias (key in dependencies)
    pub alias: String,

    /// Realm name `<realm_id>@<domain>`
    pub realm: String,

    /// Actr type (publisher/program@version)
    pub actr_type: Option<ActrType>,

    /// Strict service reference for exact fingerprint matching.
    /// Parsed from `service = "ServiceName:fingerprint"`.
    pub service: Option<ServiceRef>,
}

/// Strict service reference: proto service name + semantic fingerprint.
///
/// When present on a dependency, the runtime only connects to service
/// instances whose registered fingerprint exactly matches.
#[derive(Debug, Clone)]
pub struct ServiceRef {
    /// Proto service name (e.g., "EchoService")
    pub name: String,
    /// Proto semantic fingerprint (e.g., "abc1f3d")
    pub fingerprint: String,
}

/// ICE transport policy
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum IceTransportPolicy {
    /// Use all available candidates (default)
    #[default]
    All,
    /// Use only TURN relay candidates
    Relay,
}

/// ICE server configuration
#[derive(Clone, Debug, Default)]
pub struct IceServer {
    /// Server URL list
    pub urls: Vec<String>,
    /// Username (required for TURN servers)
    pub username: Option<String>,
    /// Credential (required for TURN servers)
    pub credential: Option<String>,
}

/// UDP port configuration
type UdpPorts = Option<(u16, u16)>;

/// WebRTC advanced parameter configuration
#[derive(Clone, Debug)]
pub struct WebRtcAdvancedConfig {
    /// Legacy UDP port range. Unsupported by the v0.20 backend and rejected
    /// during validation because upstream accepts explicit addresses only,
    /// without an atomic range allocator or pre-bound socket injection.
    pub udp_ports: UdpPorts,
    /// Fixed local UDP port for a process-shared ICE UDP mux (opt-in).
    ///
    /// **Unsupported since the webrtc-rs 0.20 migration: rejected at startup
    /// by [`WebRtcAdvancedConfig::validate`].** webrtc-rs 0.20 does not expose
    /// the shared ICE UDP mux, so honoring this option is impossible; a fixed
    /// port is a deployment precondition (firewall pinholes are opened for
    /// it), and silently binding an ephemeral port instead would present as
    /// "node healthy but unreachable". Fixed shared ports and UDP port ranges
    /// are both unsupported by the v0.20 backend and must be removed from the
    /// deployment configuration.
    pub ice_udp_mux_port: Option<u16>,
    /// NAT 1:1 public IP mapping.
    ///
    /// **Unsupported since the webrtc-rs 0.20 migration: rejected at startup
    /// by [`WebRtcAdvancedConfig::validate`].** rtc 0.20 stores
    /// `nat_1to1_ips` on the setting engine but never reads it back, so
    /// configured mappings would silently keep advertising internal host
    /// candidates in SDP while logs claim the mapping is in effect. Front
    /// the node with TURN or run it on a public interface instead.
    pub public_ips: Vec<String>,
    /// ICE host candidate acceptance min wait (ms)
    pub ice_host_acceptance_min_wait: u64,
    /// ICE srflx candidate acceptance min wait (ms)
    pub ice_srflx_acceptance_min_wait: u64,
    /// ICE prflx candidate acceptance min wait (ms)
    pub ice_prflx_acceptance_min_wait: u64,
    /// ICE relay candidate acceptance min wait (ms)
    pub ice_relay_acceptance_min_wait: u64,
}

impl WebRtcAdvancedConfig {
    /// Check whether advanced parameters are configured and prefer being Answerer
    pub fn prefer_answerer(&self) -> bool {
        // If port range or public_ips are configured, prefer being Answerer
        self.udp_ports.is_some() || !self.public_ips.is_empty()
    }

    /// Reject options that the webrtc-rs 0.20 integration cannot honor.
    ///
    /// These options are deployment preconditions — operators open firewall
    /// pinholes for them — so silently ignoring them would present as "node
    /// healthy but unreachable". Startup must fail loudly instead. Checked
    /// both at config-file parse time and before the WebRTC coordinator is
    /// constructed from a programmatically built config.
    pub fn validate(&self) -> Result<(), crate::error::ConfigError> {
        if let Some(port) = self.ice_udp_mux_port {
            return Err(crate::error::ConfigError::InvalidConfig(format!(
                "ice_udp_mux_port = {port} is not supported with webrtc-rs 0.20: \
                 the shared ICE UDP mux is not exposed upstream and every peer \
                 connection would bind an ephemeral port instead. Remove the \
                 option; fixed shared ports and UDP port ranges are not +                 available on the v0.20 backend"
            )));
        }
        if !self.public_ips.is_empty() {
            return Err(crate::error::ConfigError::InvalidConfig(format!(
                "public_ips = {:?} is not supported with webrtc-rs 0.20: rtc \
                 stores nat_1to1_ips but never applies it, so SDP would keep \
                 advertising internal addresses while the mapping appears \
                 configured. Remove the option; front the node with TURN or \
                 run it on a public interface",
                self.public_ips
            )));
        }
        if let Some((start, end)) = self.udp_ports {
            return Err(crate::error::ConfigError::InvalidConfig(format!(
                "udp_ports = {start}..{end} is not supported with webrtc-rs 0.20: \
                 upstream exposes explicit bind addresses but no atomic UDP \
                 port-range allocator or pre-bound socket injection. Remove \
                 the range and allow per-PeerConnection ephemeral ports"
            )));
        }
        Ok(())
    }
}

impl Default for WebRtcAdvancedConfig {
    fn default() -> Self {
        Self {
            udp_ports: UdpPorts::default(),
            ice_udp_mux_port: None,
            public_ips: Vec::new(),
            ice_host_acceptance_min_wait: 0,
            ice_srflx_acceptance_min_wait: 20,
            ice_prflx_acceptance_min_wait: 40,
            ice_relay_acceptance_min_wait: 100,
        }
    }
}

/// WebRTC configuration
#[derive(Clone, Debug, Default)]
pub struct WebRtcConfig {
    /// ICE server list
    pub ice_servers: Vec<IceServer>,
    /// ICE transport policy (All or Relay)
    pub ice_transport_policy: IceTransportPolicy,
    /// Advanced parameter configuration
    pub advanced: WebRtcAdvancedConfig,
}
/// Observability configuration (logging + tracing) resolved from raw config
#[derive(Debug, Clone)]
pub struct ObservabilityConfig {
    /// Filter level (e.g., "info", "debug", "warn", "info,webrtc=debug").
    /// Used when RUST_LOG environment variable is not set. Default: "info".
    pub filter_level: String,

    /// Whether to enable distributed tracing
    pub tracing_enabled: bool,

    /// OTLP/Jaeger gRPC endpoint
    pub tracing_endpoint: String,

    /// Service name reported to the tracing backend
    pub tracing_service_name: String,

    /// Whether to enable OTLP logs export (to the same endpoint as traces)
    pub logs_enabled: bool,

    /// Path to a PEM CA certificate for OTLP TLS (optional; applies to both
    /// the traces and logs exporters)
    pub ca_cert_path: Option<PathBuf>,
}

/// Web server configuration (resolved from raw config)
#[derive(Debug, Clone)]
pub struct WebConfig {
    /// HTTP server port
    pub port: u16,

    /// HTTP server bind host
    pub host: String,

    /// Absolute path to the directory to serve static files from
    pub static_dir: PathBuf,

    /// URL path to the .actr package (served from static dir)
    pub package_url: Option<String>,

    /// URL path to the shared runtime WASM
    pub runtime_wasm_url: Option<String>,
}

// ============================================================================
// ManifestConfig helper methods
// ============================================================================

impl ManifestConfig {
    /// Get the package's ActrType
    pub fn actr_type(&self) -> &ActrType {
        &self.package.actr_type
    }

    /// Get all proto file paths
    pub fn proto_paths(&self) -> Vec<&PathBuf> {
        self.exports.iter().map(|p| &p.path).collect()
    }

    /// Get all proto contents (for computing service fingerprint)
    pub fn proto_contents(&self) -> Vec<&str> {
        self.exports.iter().map(|p| p.content.as_str()).collect()
    }

    /// Find a dependency by alias
    pub fn get_dependency(&self, alias: &str) -> Option<&Dependency> {
        self.dependencies.iter().find(|d| d.alias == alias)
    }

    /// Get a script command
    pub fn get_script(&self, name: &str) -> Option<&str> {
        self.scripts.get(name).map(|s| s.as_str())
    }

    /// List all script names
    pub fn list_scripts(&self) -> Vec<&str> {
        self.scripts.keys().map(|s| s.as_str()).collect()
    }
}

// ============================================================================
// RuntimeConfig helper methods
// ============================================================================

impl RuntimeConfig {
    /// Get the package's ActrType (for registration)
    pub fn actr_type(&self) -> &ActrType {
        &self.package.actr_type
    }

    /// Get all cross-Realm dependencies.
    ///
    /// Returns an empty vec (runtime config does not carry dependencies).
    pub fn cross_realm_dependencies(&self) -> Vec<&Dependency> {
        // RuntimeConfig does not have dependencies field
        vec![]
    }

    /// Get a script command
    pub fn get_script(&self, name: &str) -> Option<&str> {
        self.scripts.get(name).map(|s| s.as_str())
    }
}

// ============================================================================
// PackageInfo helper methods
// ============================================================================

impl PackageInfo {
    /// Get publisher (ActrType.publisher)
    pub fn publisher(&self) -> &str {
        &self.actr_type.publisher
    }

    /// Get type name (ActrType.name)
    pub fn type_name(&self) -> &str {
        &self.actr_type.name
    }
}

impl BuildProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Release => "release",
        }
    }
}

// ============================================================================
// Dependency helper methods
// ============================================================================

impl Dependency {
    /// Whether this is a cross-Realm dependency
    pub fn is_cross_realm(&self, self_realm: &str) -> bool {
        self.realm != self_realm
    }

    /// Check whether exact fingerprint matching is required (i.e., `service` field exists)
    pub fn requires_exact_fingerprint(&self) -> bool {
        self.service.is_some()
    }

    /// Check whether the fingerprint matches
    ///
    /// - No `service` field: always matches (loose dependency)
    /// - Has `service` field: must match exactly
    pub fn matches_fingerprint(&self, fingerprint: &str) -> bool {
        self.service
            .as_ref()
            .map(|s| s.fingerprint == fingerprint)
            .unwrap_or(true)
    }
}

// ============================================================================
// ProtoFile helper methods
// ============================================================================

impl ProtoFile {
    /// Get file name
    pub fn file_name(&self) -> Option<&str> {
        self.path.file_name()?.to_str()
    }

    /// Get file extension
    pub fn extension(&self) -> Option<&str> {
        self.path.extension()?.to_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manifest_config_methods() {
        let config = ManifestConfig {
            package: PackageInfo {
                name: "test-service".to_string(),
                actr_type: ActrType {
                    publisher: "acme".to_string(),
                    name: "test-service".to_string(),
                    version: "1.0.0".to_string(),
                },
                description: None,
                authors: vec![],
                license: None,
            },
            exports: vec![],
            dependencies: vec![
                Dependency {
                    alias: "user-service".to_string(),
                    realm: "k7m2q9xh@example.com".to_string(),
                    actr_type: Some(ActrType {
                        publisher: "acme".to_string(),
                        name: "user-service".to_string(),
                        version: "2.1.0".to_string(),
                    }),
                    service: Some(ServiceRef {
                        name: "UserService".to_string(),
                        fingerprint: "abc123".to_string(),
                    }),
                },
                Dependency {
                    alias: "shared-logger".to_string(),
                    realm: "other@example.com".to_string(),
                    actr_type: Some(ActrType {
                        publisher: "common".to_string(),
                        name: "logging-service".to_string(),
                        version: "1.0.0".to_string(),
                    }),
                    service: None,
                },
            ],
            acl: None,
            tags: vec![],
            scripts: HashMap::new(),
            binary: None,
            build: None,
            config_dir: PathBuf::from("."),
        };

        // Test dependency lookup
        assert!(config.get_dependency("user-service").is_some());
        assert!(config.get_dependency("not-exists").is_none());

        // Test fingerprint matching
        let user_dep = config.get_dependency("user-service").unwrap();
        assert!(user_dep.matches_fingerprint("abc123"));
        assert!(!user_dep.matches_fingerprint("different"));

        let logger_dep = config.get_dependency("shared-logger").unwrap();
        assert!(logger_dep.matches_fingerprint("any-fingerprint"));
        assert!(!logger_dep.requires_exact_fingerprint());
    }

    #[test]
    fn test_runtime_config_methods() {
        let config = RuntimeConfig {
            package: PackageInfo {
                name: "test-service".to_string(),
                actr_type: ActrType {
                    publisher: "acme".to_string(),
                    name: "test-service".to_string(),
                    version: "1.0.0".to_string(),
                },
                description: None,
                authors: vec![],
                license: None,
            },
            signaling_url: Url::parse("ws://localhost:8081").unwrap(),
            realm: "k7m2q9xh@example.com".to_string(),
            issuer_endpoint: "http://localhost:8081/issuer".to_string(),
            realm_client_key: None,
            visible_in_discovery: true,
            acl: None,
            mailbox_path: None,
            scripts: HashMap::new(),
            webrtc: WebRtcConfig::default(),
            observability: ObservabilityConfig {
                filter_level: "info".to_string(),
                tracing_enabled: false,
                tracing_endpoint: "http://localhost:4317".to_string(),
                tracing_service_name: "test-service".to_string(),
                logs_enabled: false,
                ca_cert_path: None,
            },
            config_dir: PathBuf::from("."),
            trust: vec![],
            package_path: None,
            web: None,
            storage_root: None,
            wasi_data_dir: None,
            wasi_data_access: WasiDataAccess::default(),
            oci: None,
            actrium: None,
        };

        assert_eq!(config.actr_type().name, "test-service");
        assert!(config.cross_realm_dependencies().is_empty());
    }
}
