//! ASP enrollment, deployment and reconciliation shared by VM compositions.
mod prepositioned;
pub mod vm_control;
mod vm_packages;

/// Fetch the signed Service selected by an authenticated VM deployment.
/// The host independently supplies the trusted package origin and CA. A
/// successful transfer grants no permission to execute the archive.
pub async fn fetch_vm_package(
    deployment: &asp_protocol::Deployment,
    package_origin: &str,
    ca: &std::path::Path,
    destination: &std::path::Path,
) -> anyhow::Result<()> {
    vm_packages::fetch(deployment, package_origin, ca, destination).await
}

pub use vm_control::{VmControl, VmRequest};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::{IpAddr, SocketAddr},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use asp_protocol::{
    Action, Artifact, Backend, Capacity, DeliveredTask, Deployment, Enroll, Enrollment,
    KubernetesCapacity, NodeResources, Phase, Poll, RenewEnrollment, Report, ServiceAdmission,
    ServiceAdmissionReceipt, Task, WorkloadHealth, WorkloadObservation,
    artifact::{validate_digest, verify_artifact},
};
use clap::{Parser, Subcommand};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::Command, sync::watch};
use uuid::Uuid;

#[cfg(target_os = "macos")]
mod macos;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(180);
const VM_STATE_DIR: &str = "/var/lib/asp-agent";
const VM_WORKLOAD_CONTROL: &str = "/usr/local/libexec/asp-vm-workload-control";
// Leave the systemd start budget a minute to report its result.
const VM_START_TIMEOUT: Duration = Duration::from_secs(OCI_ROLLOUT_TIMEOUT.as_secs() + 60);
// Allow for scheduling and pulling the image before the runtime starts.
const ROLLOUT_TIMEOUT: Duration = Duration::from_secs(240);
const PACKAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const OCI_READINESS_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const OCI_ROLLOUT_TIMEOUT: Duration = Duration::from_secs(
    PACKAGE_DOWNLOAD_TIMEOUT.as_secs()
        + OCI_READINESS_TIMEOUT.as_secs()
        + ROLLOUT_TIMEOUT.as_secs(),
);

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Mode,
}

#[derive(Subcommand)]
enum Mode {
    Run {
        #[arg(long)]
        config: PathBuf,
    },
    Workload {
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        state: PathBuf,
        #[arg(long, default_value = "/usr/local/bin/actr")]
        actr: PathBuf,
        #[command(flatten)]
        fuel: WorkloadFuelArgs,
        #[arg(long)]
        systemd_notify: bool,
        #[arg(long)]
        monitor_resources: bool,
    },
    Ready {
        #[arg(long, conflicts_with = "ready_file")]
        state: Option<PathBuf>,
        #[arg(long)]
        ready_file: Option<PathBuf>,
    },
    ReadId {
        #[arg(long)]
        ready_file: PathBuf,
    },
}

#[derive(clap::Args, Default)]
struct WorkloadFuelArgs {
    /// Set a fixed fuel budget for this Workload.
    #[arg(long)]
    wasm_fuel_per_invocation: Option<NonZeroU64>,
    /// Cap the fuel budget requested by this Workload's signed Package.
    #[arg(long, conflicts_with = "wasm_fuel_per_invocation", value_parser = clap::value_parser!(i64).range(1..))]
    wasm_max_fuel_per_invocation: Option<i64>,
    /// Yield to the runtime every N fuel, within the existing total budget.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    wasm_fuel_yield_interval: Option<i64>,
}

#[derive(Deserialize)]
struct Config {
    #[serde(skip)]
    vm_control: Option<Arc<dyn VmControl>>,
    asp_url: Url,
    ca_certificate: PathBuf,
    state: PathBuf,
    invitation_file: Option<PathBuf>,
    capacity: Capacity,
    namespace: Option<String>,
    runtime_image: Option<String>,
    reclaim_verifier: Option<PathBuf>,
    oci_template: Option<PathBuf>,
    kubernetes_oci: Option<KubernetesOci>,
    kubectl: Option<PathBuf>,
    #[serde(default)]
    workload_host_aliases: Vec<HostAlias>,
    #[serde(default = "systemctl")]
    systemctl: PathBuf,
    #[cfg(target_os = "macos")]
    #[serde(default = "actr_path")]
    macos_actr: PathBuf,
}

#[derive(Deserialize)]
struct KubernetesOci {
    image: String,
    node_hostname: String,
    apparmor_profile: String,
    bootstrap_config_map: String,
}

#[derive(Deserialize, Serialize)]
struct HostAlias {
    ip: IpAddr,
    hostnames: Vec<String>,
}

fn systemctl() -> PathBuf {
    "/usr/bin/systemctl".into()
}

#[cfg(target_os = "macos")]
fn actr_path() -> PathBuf {
    "/usr/local/bin/actr".into()
}

#[derive(Serialize, Deserialize)]
struct RuntimeDeployment<T> {
    #[serde(default)]
    workload_revision: Option<u64>,
    #[serde(default)]
    operation_id: Option<Uuid>,
    #[serde(default)]
    asp_url: Option<String>,
    #[serde(flatten)]
    deployment: T,
}

fn runtime_deployment<'a>(config: &Config, task: &'a Task) -> RuntimeDeployment<&'a Deployment> {
    RuntimeDeployment {
        workload_revision: Some(task.revision),
        operation_id: Some(task.operation_id),
        asp_url: Some(config.asp_url.origin().ascii_serialization()),
        deployment: &task.deployment,
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    revision: u64,
    report: Option<Report>,
}

fn journal_path(state: &Path, service_id: Uuid) -> PathBuf {
    state.join("journal").join(format!("{service_id}.json"))
}

#[derive(Default, Serialize, Deserialize)]
struct Deletion {
    volume: Option<String>,
    claim_uid: Option<String>,
}

impl Config {
    fn observed_storage(&self) -> u64 {
        let ceiling = self.capacity.storage_bytes;
        self.vm_control
            .as_deref()
            .and_then(VmControl::storage_bytes)
            .map_or(ceiling, |bytes| ceiling.min(bytes))
    }

    fn enrollment_capacity(&self) -> Capacity {
        let mut observed = self.capacity.clone();
        observed.storage_bytes = self.observed_storage();
        observed
    }

    fn check_vm_storage(&self, task: &Task) -> Result<()> {
        if self.vm_control.is_some() {
            ensure!(
                (1..=self.observed_storage()).contains(&task.deployment.storage_bytes),
                "insufficient VM storage for deployment"
            );
        }
        Ok(())
    }
}

async fn capacity(config: &Config) -> Result<Capacity> {
    let mut capacity = config.enrollment_capacity();
    if matches!(capacity.backend, Backend::Vm | Backend::Macos) {
        if let Ok(cpus) = std::thread::available_parallelism() {
            capacity.cpu_millis = capacity.cpu_millis.min(cpus.get() as u64 * 1000);
        }
        if let Ok(stat) = fs::read_to_string("/proc/meminfo") {
            if let Some(kib) = stat.lines().find_map(|line| {
                line.strip_prefix("MemTotal:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            }) {
                capacity.memory_bytes = capacity.memory_bytes.min(kib.saturating_mul(1024));
            }
        }
        #[cfg(target_os = "macos")]
        if capacity.backend == Backend::Macos {
            let bytes = command(Path::new("/usr/sbin/sysctl"), &["-n", "hw.memsize"], None).await?;
            let total: u64 = String::from_utf8(bytes)?.trim().parse()?;
            capacity.memory_bytes = capacity.memory_bytes.min(total);
        }
        return Ok(capacity);
    }
    let nodes: Value =
        serde_json::from_slice(&kube(config, &["get", "nodes", "-o", "json"], None).await?)?;
    let arch = if capacity.architecture == "aarch64" {
        "arm64"
    } else if capacity.architecture == "x86_64" {
        "amd64"
    } else {
        capacity.architecture.as_str()
    };
    let mut observed = KubernetesCapacity::default();
    let mut oci_node_ready = false;
    for node in nodes["items"]
        .as_array()
        .context("missing Kubernetes nodes")?
    {
        let architecture = node["status"]["nodeInfo"]["architecture"]
            .as_str()
            .context("node has no architecture")?;
        let group = observed
            .architectures
            .entry(architecture.into())
            .or_default();
        group.nodes += 1;
        let ready = node["status"]["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|condition| condition["type"] == "Ready" && condition["status"] == "True");
        if !ready {
            continue;
        }
        let resources = &node["status"]["allocatable"];
        let cpu_quantity = resources["cpu"]
            .as_str()
            .context("node has no allocatable CPU")?;
        let millis = parse_k8s_cpu_millis(cpu_quantity)?;
        let memory_quantity = resources["memory"]
            .as_str()
            .context("node has no allocatable memory")?;
        let bytes = parse_k8s_memory_bytes(memory_quantity)?;
        add_node(&mut group.ready, millis, bytes);
        let tainted = node["spec"]["taints"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|taint| matches!(taint["effect"].as_str(), Some("NoSchedule" | "NoExecute")));
        if architecture == arch && !tainted && node["spec"]["unschedulable"] != true {
            add_node(&mut observed.eligible, millis, bytes);
            if let Some(oci) = &config.kubernetes_oci {
                oci_node_ready |=
                    node["metadata"]["labels"]["kubernetes.io/hostname"] == oci.node_hostname;
            }
        }
    }
    capacity.cpu_millis = capacity.cpu_millis.min(observed.eligible.cpu_millis);
    capacity.memory_bytes = capacity.memory_bytes.min(observed.eligible.memory_bytes);
    if !oci_node_ready {
        capacity
            .profiles
            .retain(|profile| profile != "actr.container/1");
    }
    capacity.kubernetes = Some(observed);
    Ok(capacity)
}

fn add_node(total: &mut NodeResources, cpu_millis: u64, memory_bytes: u64) {
    total.nodes += 1;
    total.cpu_millis = total.cpu_millis.saturating_add(cpu_millis);
    total.memory_bytes = total.memory_bytes.saturating_add(memory_bytes);
}

fn parse_k8s_scaled(number: &str, multiplier: f64) -> Result<u64> {
    let value: f64 = number.trim().parse()?;
    ensure!(
        value.is_finite() && value >= 0.0,
        "invalid Kubernetes resource quantity: {number}"
    );
    let scaled = (value * multiplier).floor();
    ensure!(scaled.is_finite(), "Kubernetes resource quantity overflow");
    if scaled >= u64::MAX as f64 {
        Ok(u64::MAX)
    } else {
        Ok(scaled as u64)
    }
}

fn parse_k8s_cpu_millis(quantity: &str) -> Result<u64> {
    let trimmed = quantity.trim();
    const SUFFIXES: &[(&str, f64)] = &[
        ("n", 1e-6),
        ("u", 1e-3),
        ("m", 1.0),
        ("Ki", 1024.0 * 1000.0),
        ("Mi", 1024.0 * 1024.0 * 1000.0),
        ("k", 1e6),
        ("K", 1e6),
        ("M", 1e9),
        ("G", 1e12),
    ];
    for &(suffix, multiplier) in SUFFIXES {
        if let Some(value) = trimmed.strip_suffix(suffix) {
            return parse_k8s_scaled(value, multiplier);
        }
    }
    parse_k8s_scaled(trimmed, 1000.0)
}

fn parse_k8s_memory_bytes(quantity: &str) -> Result<u64> {
    let trimmed = quantity.trim();
    const SUFFIXES: &[(&str, f64)] = &[
        ("Ki", 1024.0),
        ("Mi", 1024.0 * 1024.0),
        ("Gi", 1024.0 * 1024.0 * 1024.0),
        ("Ti", 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("Pi", 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("Ei", 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("n", 1e-9),
        ("u", 1e-6),
        ("m", 1e-3),
        ("k", 1000.0),
        ("K", 1000.0),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("E", 1e18),
    ];
    for &(suffix, multiplier) in SUFFIXES {
        if let Some(value) = trimmed.strip_suffix(suffix) {
            return parse_k8s_scaled(value, multiplier);
        }
    }
    parse_k8s_scaled(trimmed, 1.0)
}

/// Standard command-line entry using the operating system VM backend.
pub async fn cli() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    match Cli::parse().command {
        Mode::Run { config } => run(toml::from_str(&fs::read_to_string(config)?)?).await,
        Mode::Workload {
            deployment,
            state,
            actr,
            fuel,
            systemd_notify,
            monitor_resources,
        } => {
            let source = deployment
                .parent()
                .context("missing deployment directory")?;
            let document: RuntimeDeployment<Deployment> =
                serde_json::from_slice(&fs::read(&deployment)?)?;
            #[cfg(target_os = "macos")]
            let limits = (
                document.deployment.cpu_millis,
                document.deployment.memory_bytes,
                document.deployment.storage_bytes,
            );
            let work = workload(
                document,
                &state,
                &actr,
                source,
                systemd_notify,
                std::env::var_os("ASP_WORKLOAD_READY_FILE")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| state.join("ready-actor")),
                fuel,
            );
            #[cfg(target_os = "macos")]
            if monitor_resources {
                fs::create_dir_all(&state)?;
                return tokio::select! {
                    result = work => result,
                    result = macos::monitor(std::process::id(), state.clone(), limits) => result,
                };
            }
            #[cfg(not(target_os = "macos"))]
            ensure!(!monitor_resources, "resource monitoring requires macOS");
            work.await
        }
        Mode::Ready { state, ready_file } => {
            let path = ready_file
                .or_else(|| state.map(|state| state.join("ready-actor")))
                .context("readiness requires a state directory or ready file")?;
            read_actr_id(&path).map(|_| ())
        }
        Mode::ReadId { ready_file } => {
            println!("{}", read_actr_id(&ready_file)?);
            Ok(())
        }
    }
}

fn private_write(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    let directory = path
        .parent()
        .context("state file has no parent directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(directory)?;
    tmp.write_all(contents)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

fn restore_private_key_permissions(directory: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Some volume mounts widen access to files that already exist. Restore
    // private modes before Hyper reads the existing managed client keys.
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    ensure!(metadata.is_dir(), "managed key storage must be a directory");
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        if stem.len() != 64 || !stem.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        ensure!(
            entry.file_type()?.is_file(),
            "managed key must be a regular file"
        );
        let file = fs::File::open(entry.path())?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn asp_client(ca: &Path, pinned: bool, identity: Option<&[u8]>) -> Result<Client> {
    let mut builder = Client::builder()
        .use_rustls_tls()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    let roots = reqwest::Certificate::from_pem_bundle(&fs::read(ca)?)?;
    if pinned {
        // An injected VM controller enrolls against the provisioned ASP only.
        ensure!(!roots.is_empty(), "missing ASP trust anchor");
        builder = builder
            .https_only(true)
            .tls_built_in_root_certs(false)
            .no_proxy();
    }
    for cert in roots {
        builder = builder.add_root_certificate(cert);
    }
    if let Some(identity) = identity {
        builder = builder.identity(reqwest::Identity::from_pem(identity)?);
    }
    Ok(builder.build()?)
}

#[cfg(test)]
#[test]
fn pinned_vm_enrollment_needs_an_explicit_root() -> Result<()> {
    let ca = tempfile::NamedTempFile::new()?;
    assert!(asp_client(ca.path(), true, None).is_err());
    let pair = rcgen::generate_simple_self_signed(vec!["pool.example".into()])?;
    fs::write(ca.path(), pair.cert.pem())?;
    asp_client(ca.path(), true, None)?;
    Ok(())
}

struct AgentSession {
    pool_id: Uuid,
    expires_at: time::OffsetDateTime,
    client: Client,
}

impl AgentSession {
    fn new(config: &Config, enrollment: &Enrollment, private_key: &str) -> Result<Self> {
        use rustls_pki_types::{CertificateDer, pem::PemObject};

        let der = CertificateDer::from_pem_slice(enrollment.certificate.as_bytes())?;
        let (_, certificate) = x509_parser::parse_x509_certificate(der.as_ref())
            .map_err(|error| anyhow!("invalid Agent certificate: {error}"))?;
        let identity = format!("{}{}", enrollment.certificate, private_key);
        Ok(Self {
            pool_id: enrollment.pool_id,
            expires_at: certificate.validity().not_after.to_datetime(),
            client: asp_client(
                &config.ca_certificate,
                config.vm_control.is_some(),
                Some(identity.as_bytes()),
            )?,
        })
    }

    fn persist(
        config: &Config,
        enrollment: Enrollment,
        private_key: &str,
        expected_pool: Option<Uuid>,
    ) -> Result<Self> {
        ensure!(
            expected_pool.is_none_or(|id| id == enrollment.pool_id),
            "replacement Agent certificate is for a different resource pool"
        );
        let session = Self::new(config, &enrollment, private_key)?;
        ensure!(
            session.expires_at > time::OffsetDateTime::now_utc(),
            "ASP returned an expired Agent certificate"
        );
        private_write(
            &config.state.join("agent-enrollment.json"),
            &serde_json::to_vec(&enrollment)?,
        )?;
        Ok(session)
    }

    async fn refresh(&self, config: &Config, private_key: &str) -> Result<Self> {
        let enrollment = if self.expires_at <= time::OffsetDateTime::now_utc() {
            enroll(config, private_key, Some(self.pool_id)).await?
        } else {
            self.client
                .post(
                    config
                        .asp_url
                        .join(&format!("v1/agent/{}/renew", self.pool_id))?,
                )
                .json(&RenewEnrollment {
                    csr: agent_csr(private_key)?,
                })
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?
        };
        Self::persist(config, enrollment, private_key, Some(self.pool_id))
    }
}

fn agent_private_key(state: &Path) -> Result<String> {
    let path = state.join("agent-key.pem");
    match fs::read_to_string(&path) {
        Ok(key) => Ok(key),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?.serialize_pem();
            private_write(&path, key.as_bytes())?;
            Ok(key)
        }
        Err(error) => Err(error.into()),
    }
}

fn agent_csr(private_key: &str) -> Result<String> {
    let key = rcgen::KeyPair::from_pem(private_key)?;
    Ok(rcgen::CertificateParams::default()
        .serialize_request(&key)?
        .pem()?)
}

async fn enroll(config: &Config, private_key: &str, pool_id: Option<Uuid>) -> Result<Enrollment> {
    let path = config.invitation_file.as_ref().context(match pool_id {
        Some(_) => "Expired Agent certificate requires a recovery invitation for its resource pool",
        None => "Agent needs a one-time invitation",
    })?;
    let invitation = fs::read_to_string(path)?.trim().to_owned();
    Ok(
        asp_client(&config.ca_certificate, config.vm_control.is_some(), None)?
            .post(config.asp_url.join("v1/agent/enroll")?)
            .json(&Enroll {
                invitation,
                csr: agent_csr(private_key)?,
                capacity: config.enrollment_capacity(),
                pool_id,
            })
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?,
    )
}

async fn join(config: &Config, private_key: &str) -> Result<AgentSession> {
    let pool_id = match fs::read(config.state.join("agent-enrollment.json")) {
        Ok(bytes) => {
            let enrollment: Enrollment = serde_json::from_slice(&bytes)?;
            let session = AgentSession::new(config, &enrollment, private_key)?;
            if session.expires_at > time::OffsetDateTime::now_utc() {
                return Ok(session);
            }
            Some(session.pool_id)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let enrollment = enroll(config, private_key, pool_id).await?;
    AgentSession::persist(config, enrollment, private_key, pool_id)
}

/// Compose the standard enrollment, task journal and VM backend with a
/// separately trusted launcher. The deployment cannot select this provider.
///
/// Callers are responsible for initializing their own `tracing` subscriber
/// before calling this function. The configuration's `state` path must point
/// to `/var/lib/asp-agent` (`VM_STATE_DIR`), provisioned as a private
/// directory.
pub async fn run_vm(config: &Path, provider: Arc<dyn VmControl>) -> Result<()> {
    let raw = fs::read_to_string(config)
        .with_context(|| format!("could not read Agent config {}", config.display()))?;
    let mut config: Config = toml::from_str(&raw)
        .with_context(|| format!("could not parse Agent config {}", config.display()))?;
    ensure!(
        config.capacity.backend == Backend::Vm,
        "protected launcher requires a VM"
    );
    config.vm_control = Some(provider);
    run(config).await
}

// A broken or revoked delivery must never obstruct Stop or Delete.
fn refresh_authorizations(action: Option<Action>) -> bool {
    !matches!(action, Some(Action::Stop | Action::Delete))
}

#[test]
fn cleanup_does_not_depend_on_authorization_delivery() {
    assert!(!refresh_authorizations(Some(Action::Stop)));
    assert!(!refresh_authorizations(Some(Action::Delete)));
    assert!(refresh_authorizations(Some(Action::Start)));
    assert!(refresh_authorizations(Some(Action::Restart)));
    assert!(refresh_authorizations(None));
}

async fn fetch_authorizations(
    client: &reqwest::Client,
    endpoint: &url::Url,
) -> Result<Option<asp_protocol::authorization::PoolAuthorization>> {
    use asp_protocol::authorization::{MAX_DELIVERY_BYTES, PoolAuthorization};
    let mut response = client
        .get(endpoint.clone())
        .send()
        .await?
        .error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= MAX_DELIVERY_BYTES - body.len(),
            "oversized pool authorization response"
        );
        body.extend_from_slice(&chunk);
    }
    let delivery: Option<PoolAuthorization> = serde_json::from_slice(&body)?;
    ensure!(
        delivery
            .as_ref()
            .is_none_or(PoolAuthorization::valid_transport),
        "invalid pool authorization response"
    );
    Ok(delivery)
}

async fn run(config: Config) -> Result<()> {
    ensure!(
        config.asp_url.scheme() == "https"
            && config.asp_url.path() == "/"
            && config.asp_url.host_str().is_some()
            && config.asp_url.username().is_empty()
            && config.asp_url.password().is_none()
            && config.asp_url.query().is_none()
            && config.asp_url.fragment().is_none(),
        "ASP URL must be an HTTPS origin"
    );
    if config.capacity.backend == Backend::Macos {
        ensure!(cfg!(target_os = "macos"), "macos backend requires macOS");
        ensure!(
            config
                .capacity
                .profiles
                .iter()
                .all(|profile| profile == "actr.component/1"),
            "macos backend supports only actr.component/1"
        );
        ensure!(
            config.capacity.architecture == std::env::consts::ARCH,
            "macos backend architecture must match the host"
        );
        ensure!(
            config.capacity.cpu_millis > 0
                && config.capacity.memory_bytes > 0
                && config.capacity.storage_bytes > 0,
            "macos capacity budgets must be positive"
        );
        #[cfg(target_os = "macos")]
        {
            macos::validate_state(&config.state)?;
            macos::validate_domain().await?;
        }
    }
    if config.capacity.backend == Backend::Vm {
        use std::os::unix::fs::PermissionsExt;

        ensure!(
            config.state == Path::new(VM_STATE_DIR),
            "VM Agent state must use the private system unit directory {VM_STATE_DIR}"
        );
        let state = fs::symlink_metadata(&config.state)
            .context("VM Agent state must be provisioned by its systemd system unit")?;
        ensure!(
            state.is_dir() && state.permissions().mode() & 0o077 == 0,
            "VM Agent state must be a private directory"
        );
    }
    fs::create_dir_all(&config.state)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(config.state.join("agent.lock"))?;
    lock.try_lock()
        .context("another Agent already owns this state directory")?;
    fs::create_dir_all(config.state.join("journal"))?;
    #[cfg(target_os = "macos")]
    if config.capacity.backend == Backend::Macos {
        macos::restore(&config).await?;
    }
    if config.capacity.backend == Backend::Kubernetes {
        config
            .namespace
            .as_ref()
            .context("Kubernetes Agent requires a Namespace")?;
        config
            .runtime_image
            .as_ref()
            .context("Kubernetes Agent requires a runtime image")?;
        config
            .capacity
            .storage_class
            .as_ref()
            .context("Kubernetes Agent requires a StorageClass")?;
        config
            .reclaim_verifier
            .as_ref()
            .context("Kubernetes Agent requires a storage backend reclamation verifier")?;
    }
    if config
        .capacity
        .profiles
        .iter()
        .any(|profile| profile == "actr.container/1")
    {
        let template = config
            .oci_template
            .as_ref()
            .context("OCI requires a locally provisioned host configuration")?;
        oci_configuration(template, &"0".repeat(64), actr_pack::MAX_ARCHIVE_BYTES)?;
        if config.capacity.backend == Backend::Kubernetes {
            let oci = config
                .kubernetes_oci
                .as_ref()
                .context("Kubernetes OCI requires a runtime image, node, AppArmor profile and bootstrap ConfigMap")?;
            ensure!(
                !oci.image.is_empty()
                    && !oci.node_hostname.is_empty()
                    && !oci.apparmor_profile.is_empty()
                    && !oci.bootstrap_config_map.is_empty(),
                "Kubernetes OCI settings must not be empty"
            );
        }
    }
    let private_key = agent_private_key(&config.state)?;
    let mut session = loop {
        match join(&config, &private_key).await {
            Ok(session) => break session,
            Err(error) => {
                tracing::warn!(%error, "Agent enrollment failed");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    };
    let pool_id = session.pool_id;
    tracing::info!(%pool_id, "ASP Agent enrolled");
    let endpoint = config.asp_url.join(&format!("v1/agent/{pool_id}/poll"))?;
    let authorizations_endpoint = config
        .asp_url
        .join(&format!("v1/agent/{pool_id}/authorizations"))?;
    let probe_url = config
        .asp_url
        .join(&format!("v1/agent/{pool_id}/pool-packages"))?;
    let mut inspector: Option<tokio::task::JoinHandle<()>> = None;
    let mut staged_authorizations: Option<Option<u64>> = None;
    let pending_path = config.state.join("pending-report.json");
    let mut report: Option<Report> = match fs::read(&pending_path) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let config = Arc::new(config);
    let (samples, mut observations) = watch::channel(None);
    let mut completed_starts = BTreeMap::new();
    tokio::spawn(observe_workloads(config.clone(), samples));
    let mut next_refresh_attempt = tokio::time::Instant::now();
    loop {
        if session.expires_at - time::OffsetDateTime::now_utc() <= time::Duration::days(14)
            && tokio::time::Instant::now() >= next_refresh_attempt
        {
            match session.refresh(&config, &private_key).await {
                Ok(replacement) => {
                    session = replacement;
                    tracing::info!(%pool_id, expires_at = %session.expires_at, "Agent certificate refreshed");
                }
                Err(error) => {
                    tracing::warn!(%error, %pool_id, "Could not refresh Agent certificate")
                }
            }
            next_refresh_attempt = tokio::time::Instant::now() + Duration::from_secs(60);
        }
        let client = &session.client;
        if config.capacity.backend == Backend::Vm
            && config.vm_control.is_none()
            && config.oci_template.is_some()
            && inspector.as_ref().is_none_or(|job| job.is_finished())
        {
            let client = client.clone();
            let url = probe_url.clone();
            let template = config.oci_template.clone();
            inspector = Some(tokio::spawn(async move {
                if let Err(error) = prepositioned::probe(client, url, template).await {
                    tracing::debug!(%error,"Local package inspection unavailable");
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }));
        }
        let capacity = match capacity(&config).await {
            Ok(capacity) => capacity,
            Err(error) => {
                tracing::warn!(%error, "could not observe pool capacity");
                let mut capacity = config.enrollment_capacity();
                capacity.cpu_millis = 0;
                capacity.memory_bytes = 0;
                capacity
            }
        };
        let fresh_asp_deployment_v1 = config
            .vm_control
            .as_ref()
            .is_some_and(|control| control.accepts_direct_deployments());
        let response = client
            .post(endpoint.clone())
            .json(&Poll {
                capacity: capacity.clone(),
                reports: report.iter().cloned().collect(),
                observations: fresh_observations(&mut observations, &mut completed_starts),
                busy: false,
                managed_service_invite_v1: true,
                fresh_asp_deployment_v1,
            })
            .send()
            .await;
        let response = match response.and_then(reqwest::Response::error_for_status) {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(%error, "ASP polling failed");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        let task: Option<DeliveredTask> = match response.json().await {
            Ok(task) => task,
            Err(error) => {
                tracing::warn!(%error, "invalid ASP response");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        if let Some(control) = &config.vm_control
            && control.accepts_authorizations()
            && !fresh_asp_deployment_v1
            && refresh_authorizations(task.as_ref().map(|d| d.task.action))
        {
            let stage = async {
                let delivery = fetch_authorizations(client, &authorizations_endpoint).await?;
                let sequence = delivery.as_ref().map(|delivery| delivery.sequence);
                if staged_authorizations != Some(sequence) {
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        control.stage_authorizations(delivery),
                    )
                    .await??;
                    staged_authorizations = Some(sequence);
                }
                Ok::<_, anyhow::Error>(())
            };
            if !matches!(
                tokio::time::timeout(Duration::from_secs(8), stage).await,
                Ok(Ok(()))
            ) {
                tracing::warn!("could not stage ASP pool authorizations");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        }
        if report.take().is_some() {
            fs::remove_file(&pending_path)?;
        }
        if let Some(DeliveredTask {
            mut task,
            service_admission,
            direct_deployment,
        }) = task
        {
            ensure!(
                task.pool_id == pool_id,
                "task is assigned to a different resource pool"
            );
            if matches!(task.action, Action::Start | Action::Restart) {
                let matches = fresh_asp_deployment_v1 == direct_deployment.is_some()
                    && direct_deployment
                        .as_ref()
                        .is_none_or(|approval| approval.matches_task(&task));
                if !matches {
                    let result = Report {
                        operation_id: task.operation_id,
                        service_id: task.service_id,
                        revision: task.revision,
                        phase: Phase::Failed,
                        actr_id: None,
                        detail: "task does not match the Agent deployment authority".into(),
                    };
                    private_write(&pending_path, &serde_json::to_vec(&result)?)?;
                    report = Some(result);
                    continue;
                }
            }
            match admit_service(&config, client, &mut task, service_admission).await {
                Ok(true) => {}
                Ok(false) => {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
                Err(error) => {
                    let result = Report {
                        operation_id: task.operation_id,
                        service_id: task.service_id,
                        revision: task.revision,
                        phase: Phase::Failed,
                        actr_id: None,
                        detail: error.to_string(),
                    };
                    private_write(&pending_path, &serde_json::to_vec(&result)?)?;
                    report = Some(result);
                    continue;
                }
            }
            let work = execute(&config, &task);
            tokio::pin!(work);
            let result = loop {
                tokio::select! {
                    result = &mut work => break result?,
                    _ = tokio::time::sleep(Duration::from_secs(25)) => {
                        let mut current = capacity.clone();
                        current.storage_bytes = config.observed_storage();
                        let heartbeat = client.post(endpoint.clone()).json(&Poll {
                            capacity: current, reports: Vec::new(),
                            observations: fresh_observations(&mut observations, &mut completed_starts), busy: true,
                            managed_service_invite_v1: true,
                            fresh_asp_deployment_v1,
                        }).send();
                        if let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(5), heartbeat).await {
                            tracing::warn!(%error, "Agent heartbeat failed while executing an operation");
                        }
                    }
                }
            };
            if result.phase == Phase::Succeeded
                && matches!(task.action, Action::Start | Action::Restart)
            {
                completed_starts.insert(
                    (task.service_id, task.revision),
                    tokio::time::Instant::now(),
                );
            }
            private_write(&pending_path, &serde_json::to_vec(&result)?)?;
            report = Some(result);
        }
    }
}

async fn admit_service(
    config: &Config,
    client: &Client,
    task: &mut Task,
    admission: Option<ServiceAdmission>,
) -> Result<bool> {
    use actr_protocol::{
        app_profile::{AppProfile, AppStatus, MembershipMode},
        realm_membership::{MembershipOp, MembershipRequest, RealmClientKeyFile, body_sha256},
    };

    if !task.agent_redeems_invite || !matches!(task.action, Action::Start | Action::Restart) {
        return Ok(true);
    }
    ensure!(
        task.realm_client.is_none(),
        "invitation task carried an unexpected Service key"
    );
    let admission = admission.context("Service task is missing an invitation or receipt")?;
    let (package_ref, code, joined) = match &admission {
        ServiceAdmission::AwaitingInvite => return Ok(false),
        ServiceAdmission::JoinRequired {
            package_ref,
            service_invite,
            ..
        } => (package_ref, Some(service_invite), None),
        ServiceAdmission::Joined {
            package_ref,
            key_id,
        } => (package_ref, None, Some(key_id)),
    };
    // The ASP verifies the signed bytes before queuing this mutually authenticated task.
    let profile: AppProfile = serde_json::from_str(
        task.deployment
            .realm_profile
            .as_deref()
            .context("missing signed App Profile")?,
    )?;
    let selection = profile
        .selection
        .as_ref()
        .context("missing App Profile packages")?;
    let package = selection
        .packages
        .get(package_ref)
        .context("Service package is not selected")?;
    let artifact = &task.deployment.package.service;
    ensure!(
        profile.app.name == task.deployment.realm
            && profile.sequence == task.deployment.profile_sequence
            && profile.app.status == AppStatus::Active
            && profile.policy.membership == MembershipMode::InviteOnly
            && task
                .deployment
                .package_ref
                .as_ref()
                .is_none_or(|selected| selected == package_ref)
            && package_ref != &selection.front_package
            && package.r#type == artifact.actor_type
            && package.fixed_digest() == Some(artifact.sha256.as_str()),
        "Service invitation does not match the signed App Profile"
    );
    let directory = config.state.join("service-membership");
    fs::create_dir_all(&directory)?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    let scope = body_sha256(format!("{}\0{package_ref}", profile.app.name).as_bytes());
    let path = directory.join(format!("{}-{scope}.json", task.service_id));
    if !path.try_exists()? {
        ensure!(
            joined.is_none(),
            "the local key for this joined Service is missing"
        );
        let mut seed = [0; 32];
        rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut seed)
            .map_err(|_| anyhow!("could not generate Service key"))?;
        let key = ed25519_dalek::SigningKey::from_bytes(&seed);
        let credential = RealmClientKeyFile::new(
            &profile.app.name,
            &profile.provider.id,
            &profile.issuer.url,
            &key,
        );
        // Another process resuming this state directory must never replace the key.
        use std::io::Write;
        let mut staged = tempfile::NamedTempFile::new_in(&directory)?;
        staged.write_all(&serde_json::to_vec(&credential)?)?;
        staged.as_file().sync_all()?;
        if let Err(error) = staged.persist_noclobber(&path)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
        fs::File::open(&directory)?.sync_all()?;
    }
    let (credential, key) = RealmClientKeyFile::read(&path)?;
    ensure!(
        credential.realm == profile.app.name
            && credential.provider_id == profile.provider.id
            && credential.issuer == profile.issuer.url,
        "stored Service key belongs to a different application"
    );
    if let Some(code) = code {
        let mut proof = MembershipRequest::new(
            MembershipOp::RedeemManagedServiceInvite,
            &credential.realm,
            &credential.provider_id,
            &Uuid::new_v4().to_string(),
        );
        proof.managed_task = Some(task.managed_scope(package_ref));
        proof.public_key = Some(credential.public_key.clone());
        proof.invite = Some(code.clone());
        let endpoint = config.asp_url.join(&format!(
            "v1/agent/{}/services/{}/redeem",
            task.pool_id, task.service_id,
        ))?;
        let response = client.post(endpoint).json(&proof.sign(&key)).send().await;
        let response = match response.and_then(reqwest::Response::error_for_status) {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(%error, service_id = %task.service_id, "Service redemption pending");
                return Ok(false);
            }
        };
        let receipt: ServiceAdmissionReceipt = match response.json().await {
            Ok(receipt) => receipt,
            Err(error) => {
                tracing::warn!(%error, service_id = %task.service_id, "Service redemption receipt unavailable");
                return Ok(false);
            }
        };
        ensure!(
            receipt.app_id == credential.realm
                && receipt.package_ref == *package_ref
                && receipt.key_id == credential.key_id,
            "Issuer returned a different Service identity"
        );
    } else {
        ensure!(
            joined == Some(&credential.key_id),
            "joined Service key does not match local state"
        );
    }
    task.realm_client = Some(credential);
    Ok(true)
}

type ObservationBatch = Option<(tokio::time::Instant, Vec<WorkloadObservation>)>;

fn fresh_observations(
    receiver: &mut watch::Receiver<ObservationBatch>,
    completed_starts: &mut BTreeMap<(Uuid, u64), tokio::time::Instant>,
) -> Vec<WorkloadObservation> {
    if !receiver.has_changed().unwrap_or(false) {
        return Vec::new();
    }
    let batch = receiver.borrow_and_update();
    let Some((sampled_at, observations)) = batch.as_ref() else {
        return Vec::new();
    };
    // Each backend samples the whole pool serially. Once a scan starts after
    // completion, no older batch for this revision can arrive later.
    completed_starts.retain(|_, completed| *completed >= *sampled_at);
    if sampled_at.elapsed() >= Duration::from_secs(30) {
        return Vec::new();
    }
    observations
        .iter()
        .filter(|sample| {
            sample.health != WorkloadHealth::NotReady
                || !completed_starts.contains_key(&(sample.service_id, sample.revision))
        })
        .cloned()
        .collect()
}

async fn observe_workloads(config: Arc<Config>, samples: watch::Sender<ObservationBatch>) {
    let mut interval = tokio::time::interval(Duration::from_secs(15));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = samples.closed() => return,
            _ = interval.tick() => {}
        }
        let sampled_at = tokio::time::Instant::now();
        let observe = async {
            match config.capacity.backend {
                Backend::Kubernetes => {
                    let pods = kube(
                        &config,
                        &["get", "pods", "-l", "actrium.io/asp-service", "-o", "json"],
                        None,
                    )
                    .await?;
                    let pods = serde_json::from_slice::<Value>(&pods)?;
                    Ok::<_, anyhow::Error>(
                        pods["items"]
                            .as_array()
                            .context("missing managed Kubernetes Pods")?
                            .iter()
                            .filter_map(observe_pod)
                            .collect(),
                    )
                }
                Backend::Vm => {
                    let units = if let Some(control) = &config.vm_control {
                        vm_control::invoke(
                            control.as_ref(),
                            VmRequest::List,
                            Duration::from_secs(10),
                        )
                        .await?
                    } else {
                        command(
                            &config.systemctl,
                            &[
                                "--system",
                                "show",
                                "--all",
                                "--no-pager",
                                "--property=Id,ActiveState,SubState,MainPID,StatusText",
                                "asp-workload@*.service",
                            ],
                            None,
                        )
                        .await?
                    };
                    Ok(String::from_utf8(units)?
                        .split("\n\n")
                        .filter_map(|unit| observe_vm_unit(unit, &config.state))
                        .collect())
                }
                Backend::Macos => observe_macos(&config).await,
            }
        };
        let result = tokio::select! {
            _ = samples.closed() => return,
            result = tokio::time::timeout(Duration::from_secs(10), observe) => result,
        };
        match result {
            Ok(Ok(observations)) => {
                if samples.send(Some((sampled_at, observations))).is_err() {
                    return;
                }
            }
            Ok(Err(error)) => tracing::warn!(%error, "could not observe managed Workloads"),
            Err(_) => tracing::warn!("managed Workload observation timed out"),
        }
    }
}

async fn observe_macos(config: &Config) -> Result<Vec<WorkloadObservation>> {
    #[cfg(target_os = "macos")]
    return macos::observe(config).await;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = config;
        Err(anyhow!("macos backend requires macOS"))
    }
}

async fn macos_task(config: &Config, task: &Task) -> Result<Option<String>> {
    #[cfg(target_os = "macos")]
    return macos::execute(config, task).await;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (config, task);
        Err(anyhow!("macos backend requires macOS"))
    }
}

fn observe_pod(pod: &Value) -> Option<WorkloadObservation> {
    let service_id = pod["metadata"]["labels"]["actrium.io/asp-service"]
        .as_str()?
        .parse::<Uuid>()
        .ok()?;
    if pod["metadata"]["name"].as_str()? != format!("asp-{}-0", service_id.simple()) {
        return None;
    }
    let revision = pod["metadata"]["annotations"]["actrium.io/asp-revision"]
        .as_str()?
        .parse()
        .ok()?;
    let ready = pod["metadata"]["deletionTimestamp"].is_null()
        && pod["status"]["conditions"]
            .as_array()
            .is_some_and(|conditions| {
                conditions
                    .iter()
                    .any(|condition| condition["type"] == "Ready" && condition["status"] == "True")
            });
    let reason = pod["status"]["containerStatuses"]
        .as_array()
        .and_then(|containers| {
            containers
                .iter()
                .find(|container| container["name"] == "workload")
        })
        .and_then(|container| container["state"]["waiting"]["reason"].as_str())
        .or_else(|| pod["status"]["reason"].as_str());
    Some(WorkloadObservation {
        service_id,
        revision,
        health: if ready {
            WorkloadHealth::Ready
        } else {
            WorkloadHealth::NotReady
        },
        reason: if ready {
            None
        } else {
            Some(reason.unwrap_or("Pod is not ready").into())
        },
    })
}

fn ready_pod_identity(
    pod: &Value,
    service_id: Uuid,
    revision: u64,
    operation_id: Uuid,
) -> Result<(String, String, u64)> {
    let observation = observe_pod(pod).context("invalid managed Pod")?;
    ensure!(
        observation.service_id == service_id
            && observation.revision == revision
            && observation.health == WorkloadHealth::Ready,
        "Pod is not ready for this deployment revision"
    );
    ensure!(
        pod["metadata"]["annotations"]["actrium.io/asp-operation"] == operation_id.to_string(),
        "Pod belongs to a different deployment operation"
    );
    let container = pod["status"]["containerStatuses"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["name"] == "workload"))
        .context("missing workload container status")?;
    ensure!(
        container["ready"] == true && container["state"]["running"].is_object(),
        "workload container is not running and ready"
    );
    Ok((
        pod["metadata"]["uid"]
            .as_str()
            .context("Pod has no UID")?
            .into(),
        container["containerID"]
            .as_str()
            .context("container has no ID")?
            .into(),
        container["restartCount"]
            .as_u64()
            .context("container has no restart count")?,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VmStatusKind {
    Ready,
    NotReady,
}

fn vm_workload_status(status: &str) -> Option<(VmStatusKind, u64, Uuid)> {
    let (kind, rest) = if let Some(rest) = status.strip_prefix("ASP_WORKLOAD_READY ") {
        (VmStatusKind::Ready, rest)
    } else {
        let rest = status.strip_prefix("ASP_WORKLOAD_NOT_READY ")?;
        (VmStatusKind::NotReady, rest)
    };
    let (revision, operation) = rest.split_once(' ')?;
    Some((kind, revision.parse().ok()?, operation.parse().ok()?))
}

fn vm_ready_status(status: &str) -> Option<(u64, Uuid)> {
    match vm_workload_status(status)? {
        (VmStatusKind::Ready, revision, operation) => Some((revision, operation)),
        (VmStatusKind::NotReady, _, _) => None,
    }
}

fn observe_vm_unit(unit: &str, state: &Path) -> Option<WorkloadObservation> {
    let properties: BTreeMap<_, _> = unit
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let name = properties
        .get("Id")?
        .strip_prefix("asp-workload@")?
        .strip_suffix(".service")?;
    let service_id: Uuid = name.parse().ok()?;
    let parsed_status = properties
        .get("StatusText")
        .and_then(|status| vm_workload_status(status));
    let active = *properties.get("ActiveState")?;
    let substate = *properties.get("SubState")?;
    let running = active == "active"
        && substate == "running"
        && properties
            .get("MainPID")
            .and_then(|pid| pid.parse::<u32>().ok())
            .is_some_and(|pid| pid > 0);
    if running {
        let (kind, revision, _) = parsed_status?;
        return Some(match kind {
            VmStatusKind::Ready => WorkloadObservation {
                service_id,
                revision,
                health: WorkloadHealth::Ready,
                reason: None,
            },
            VmStatusKind::NotReady => WorkloadObservation {
                service_id,
                revision,
                health: WorkloadHealth::NotReady,
                reason: Some("workload lost signaling reachability".into()),
            },
        });
    }
    let journal = fs::read(journal_path(state, service_id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Journal>(&bytes).ok());
    let revision = journal
        .map(|entry| entry.revision)
        .or_else(|| parsed_status.map(|status| status.1))?;
    Some(WorkloadObservation {
        service_id,
        revision,
        health: WorkloadHealth::NotReady,
        reason: Some(format!("systemd unit is {active} ({substate})")),
    })
}

async fn execute(config: &Config, task: &Task) -> Result<Report> {
    if config.capacity.backend == Backend::Vm {
        let action = match task.action {
            Action::Start | Action::Restart => "start",
            Action::Stop | Action::Delete => "stop",
        };
        if let Err(error) = VmRequest::for_task(action, task) {
            return Ok(Report {
                operation_id: task.operation_id,
                service_id: task.service_id,
                revision: task.revision,
                phase: Phase::Failed,
                actr_id: None,
                detail: format!("{error:#}"),
            });
        }
    }
    let path = journal_path(&config.state, task.service_id);
    match fs::read(&path) {
        Ok(bytes) => {
            let prior: Journal = serde_json::from_slice(&bytes)?;
            if prior.revision > task.revision {
                return Ok(Report {
                    operation_id: task.operation_id,
                    service_id: task.service_id,
                    revision: task.revision,
                    phase: Phase::Failed,
                    actr_id: None,
                    detail: "received an older deployment revision".into(),
                });
            }
            if prior.revision == task.revision {
                if let Some(report) = prior.report {
                    if report.operation_id != task.operation_id {
                        return Ok(Report {
                            operation_id: task.operation_id,
                            service_id: task.service_id,
                            revision: task.revision,
                            phase: Phase::Failed,
                            actr_id: None,
                            detail: "revision has already been applied by a different operation"
                                .into(),
                        });
                    }
                    return Ok(report);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    private_write(
        &path,
        &serde_json::to_vec(&Journal {
            revision: task.revision,
            report: None,
        })?,
    )?;
    let result = match config.capacity.backend {
        Backend::Vm => vm(config, task).await,
        Backend::Kubernetes => kubernetes(config, task).await,
        Backend::Macos => macos_task(config, task).await,
    };
    let (phase, actr_id, detail) = match result {
        Ok(actr_id) => (
            Phase::Succeeded,
            actr_id,
            format!("{:?} completed", task.action),
        ),
        Err(error) => (Phase::Failed, None, format!("{error:#}")),
    };
    let report = Report {
        operation_id: task.operation_id,
        service_id: task.service_id,
        revision: task.revision,
        phase,
        actr_id,
        detail,
    };
    private_write(
        &path,
        &serde_json::to_vec(&Journal {
            revision: task.revision,
            report: Some(report.clone()),
        })?,
    )?;
    Ok(report)
}

async fn command(path: &Path, args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>> {
    command_with_timeout(path, args, input, COMMAND_TIMEOUT).await
}

async fn command_with_timeout(
    path: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut child = Command::new(path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true)
        .spawn()?;
    let output = tokio::time::timeout(timeout, async {
        if let Some(bytes) = input {
            let mut stdin = child.stdin.take().context("missing subprocess stdin")?;
            stdin.write_all(&bytes).await?;
            drop(stdin);
        }
        Ok::<_, anyhow::Error>(child.wait_with_output().await?)
    })
    .await??;
    ensure!(
        output.status.success(),
        "{} {} failed ({})",
        path.display(),
        args.first().copied().unwrap_or_default(),
        output.status
    );
    Ok(output.stdout)
}

fn read_actr_id(path: &Path) -> Result<String> {
    use std::io::Read;

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "ready file must be a regular file"
    );
    let mut buffer = Vec::new();
    file.take(513).read_to_end(&mut buffer)?;
    ensure!(buffer.len() <= 512, "ready file exceeds size limit");
    let actor = String::from_utf8(buffer)?;
    let trimmed = actor.trim();
    actr_protocol::ActrId::from_string_repr(trimmed)?;
    Ok(trimmed.into())
}

async fn vm_control_output(
    config: &Config,
    action: &str,
    task: &Task,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let service = task.service_id;
    if let Some(control) = &config.vm_control {
        let request = VmRequest::for_task(action, task)?;
        return vm_control::invoke(control.as_ref(), request, timeout)
            .await
            .with_context(|| format!("could not {action} VM Workload {service}"));
    }
    command_with_timeout(
        Path::new("/usr/bin/sudo"),
        &["-n", VM_WORKLOAD_CONTROL, action, &service.to_string()],
        None,
        timeout,
    )
    .await
    .with_context(|| format!("could not {action} VM Workload {service}"))
}

async fn control_vm_workload(
    config: &Config,
    action: &str,
    task: &Task,
    timeout: Duration,
) -> Result<()> {
    vm_control_output(config, action, task, timeout)
        .await
        .map(drop)
}

async fn vm_unit_properties(config: &Config, service: Uuid) -> Result<String> {
    if let Some(control) = &config.vm_control {
        let response = vm_control::invoke(
            control.as_ref(),
            VmRequest::Status { service },
            Duration::from_secs(15),
        )
        .await?;
        return Ok(String::from_utf8(response)?);
    }
    let unit = format!("asp-workload@{service}.service");
    let status = command(
        &config.systemctl,
        &[
            "--system",
            "show",
            "--all",
            "--property=ActiveState,SubState,MainPID,StatusText",
            &unit,
        ],
        None,
    )
    .await?;
    Ok(String::from_utf8(status)?)
}

async fn vm(config: &Config, task: &Task) -> Result<Option<String>> {
    let directory = config
        .state
        .join("services")
        .join(task.service_id.to_string());
    match task.action {
        Action::Start | Action::Restart => {
            VmRequest::for_task("start", task)?;
            // Refuse unplaceable requests before touching a prior deployment.
            config.check_vm_storage(task)?;
            ensure!(
                config
                    .capacity
                    .profiles
                    .contains(&task.deployment.package.profile),
                "Workload Profile no longer supported"
            );
            fs::create_dir_all(&directory)?;
            private_write(
                &directory.join("deployment.json"),
                &serde_json::to_vec(&runtime_deployment(config, task))?,
            )?;

            // The system unit passes only these named files as read-only credentials.
            // Empty files represent optional inputs and replace any stale values.
            let realm_client = task
                .realm_client
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()?;
            private_write(
                &directory.join("realm-client.json"),
                realm_client.as_deref().unwrap_or_default(),
            )?;
            let oci = if task.deployment.package.profile == "actr.container/1" {
                let source = config
                    .oci_template
                    .as_ref()
                    .context("missing OCI host configuration")?;
                fs::read(source)?
            } else {
                Vec::new()
            };
            private_write(&directory.join("oci-host.toml"), &oci)?;
            private_write(
                &directory.join("asp-ca.pem"),
                &fs::read(&config.ca_certificate)?,
            )?;
            let cpu_quota = (task.deployment.cpu_millis / 10).max(1);
            let limits = format!(
                "CPU_QUOTA={cpu_quota}%\nMEMORY_MAX={}\n",
                task.deployment.memory_bytes
            );
            private_write(&directory.join("limits.env"), limits.as_bytes())?;

            let status = vm_unit_properties(config, task.service_id).await?;
            let ready_identity = status
                .lines()
                .find_map(|line| line.strip_prefix("StatusText=").and_then(vm_ready_status));
            let live = status.lines().any(|line| {
                matches!(
                    line,
                    "ActiveState=active" | "ActiveState=activating" | "ActiveState=reloading"
                )
            });
            if live
                && (task.action == Action::Restart
                    || ready_identity != Some((task.revision, task.operation_id)))
            {
                // An earlier attempt can have timed out while systemd kept starting it.
                control_vm_workload(config, "stop", task, COMMAND_TIMEOUT).await?;
            }
            // A mount can disappear during provisioning or a lengthy stop.
            config.check_vm_storage(task)?;
            if let Err(error) = control_vm_workload(config, "start", task, VM_START_TIMEOUT).await {
                let _ = control_vm_workload(config, "stop", task, COMMAND_TIMEOUT).await;
                return Err(error);
            }
            let status = vm_unit_properties(config, task.service_id).await?;
            let (revision, operation) = status
                .lines()
                .find_map(|line| line.strip_prefix("StatusText=").and_then(vm_ready_status))
                .context("VM Workload did not report its deployment identity")?;
            ensure!(
                revision == task.revision && operation == task.operation_id,
                "VM Workload reported a different deployment operation"
            );
            ensure!(
                status.lines().any(|line| line == "ActiveState=active")
                    && status.lines().any(|line| line == "SubState=running"),
                "VM Workload is not running"
            );
            let bytes = vm_control_output(config, "read-ready", task, COMMAND_TIMEOUT).await?;
            let actr_id = String::from_utf8(bytes)?.trim().to_owned();
            actr_protocol::ActrId::from_string_repr(&actr_id)?;
            ensure!(
                vm_unit_properties(config, task.service_id).await? == status,
                "VM Workload changed while reading readiness"
            );
            Ok(Some(actr_id))
        }
        Action::Stop | Action::Delete => {
            VmRequest::for_task("stop", task)?;
            control_vm_workload(config, "stop", task, COMMAND_TIMEOUT).await?;
            if task.action == Action::Delete {
                control_vm_workload(config, "clean", task, COMMAND_TIMEOUT).await?;
                if directory.exists() {
                    fs::remove_dir_all(&directory)?;
                    fs::File::open(
                        directory
                            .parent()
                            .context("missing Service parent directory")?,
                    )?
                    .sync_all()?;
                }
            }
            Ok(None)
        }
    }
}

#[cfg(target_os = "linux")]
fn notify_systemd_status(
    ready: bool,
    revision: Option<u64>,
    operation_id: Option<Uuid>,
) -> Result<()> {
    use std::{
        os::linux::net::SocketAddrExt,
        os::unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    };

    let address =
        std::env::var_os("NOTIFY_SOCKET").context("missing systemd notification socket")?;
    let addr = match address.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(Path::new(&address))?,
    };
    let socket = UnixDatagram::unbound()?;
    let tag = if ready {
        "ASP_WORKLOAD_READY"
    } else {
        "ASP_WORKLOAD_NOT_READY"
    };
    let status = match (revision, operation_id) {
        (Some(revision), Some(operation)) => {
            format!("READY=1\nSTATUS={tag} {revision} {operation}")
        }
        _ => "READY=1".into(),
    };
    socket.send_to_addr(status.as_bytes(), &addr)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn notify_systemd_status(
    _ready: bool,
    _revision: Option<u64>,
    _operation_id: Option<Uuid>,
) -> Result<()> {
    Err(anyhow!("systemd readiness requires Linux"))
}

fn notify_systemd_ready(revision: Option<u64>, operation_id: Option<Uuid>) -> Result<()> {
    notify_systemd_status(true, revision, operation_id)
}

async fn kube(config: &Config, args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>> {
    kube_with_timeout(config, args, input, COMMAND_TIMEOUT).await
}

async fn kube_with_timeout(
    config: &Config,
    args: &[&str],
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let path = config
        .kubectl
        .as_deref()
        .unwrap_or_else(|| Path::new("/usr/local/bin/kubectl"));
    let namespace = config.namespace.as_deref().context("missing Namespace")?;
    let request_timeout = format!("--request-timeout={}s", timeout.as_secs() - 20);
    let mut command_args = vec!["--namespace", namespace, &request_timeout];
    command_args.extend_from_slice(args);
    command_with_timeout(path, &command_args, input, timeout).await
}

async fn kube_get(config: &Config, kind: &str, name: &str) -> Result<Option<Value>> {
    let bytes = kube(
        config,
        &["get", kind, name, "--ignore-not-found", "-o", "json"],
        None,
    )
    .await?;
    if bytes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
}

fn owned(object: &Value, service_id: Uuid) -> Result<()> {
    ensure!(
        object["metadata"]["labels"]["actrium.io/asp-service"].as_str()
            == Some(service_id.to_string().as_str()),
        "Kubernetes object belongs to a different Service"
    );
    Ok(())
}

async fn kubernetes(config: &Config, task: &Task) -> Result<Option<String>> {
    let name = format!("asp-{}", task.service_id.simple());
    let pod = format!("{name}-0");
    for kind in ["statefulset", "pvc", "secret", "service"] {
        if let Some(object) = kube_get(config, kind, &name).await? {
            owned(&object, task.service_id)?;
        }
    }
    if matches!(task.action, Action::Stop | Action::Delete) {
        if kube_get(config, "statefulset", &name).await?.is_some() {
            kube(
                config,
                &["scale", "statefulset", &name, "--replicas=0"],
                None,
            )
            .await?;
            if kube_get(config, "pod", &pod).await?.is_some() {
                if let Err(error) = kube(
                    config,
                    &[
                        "wait",
                        "--for=delete",
                        &format!("pod/{pod}"),
                        "--timeout=120s",
                    ],
                    None,
                )
                .await
                {
                    if kube_get(config, "pod", &pod).await?.is_some() {
                        return Err(error);
                    }
                }
            }
        }
        if task.action == Action::Delete {
            let journal = config
                .state
                .join("journal")
                .join(format!("{}.deletion", task.service_id));
            let mut deletion = if journal.exists() {
                serde_json::from_slice(&fs::read(&journal)?)?
            } else {
                Deletion::default()
            };
            if let Some(claim) = kube_get(config, "pvc", &name).await? {
                let uid = claim["metadata"]["uid"]
                    .as_str()
                    .context("PVC has no UID")?;
                ensure!(
                    deletion
                        .claim_uid
                        .as_deref()
                        .is_none_or(|previous| previous == uid),
                    "PVC has been replaced since deletion began"
                );
                deletion.claim_uid = Some(uid.into());
                deletion.volume = claim["spec"]["volumeName"].as_str().map(str::to_owned);
                private_write(&journal, &serde_json::to_vec(&deletion)?)?;
            }
            for kind in ["statefulset", "secret", "service", "pvc"] {
                kube(
                    config,
                    &["delete", kind, &name, "--ignore-not-found", "--wait=false"],
                    None,
                )
                .await?;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
                while kube_get(config, kind, &name).await?.is_some() {
                    ensure!(
                        tokio::time::Instant::now() < deadline,
                        "timed out waiting for Kubernetes {kind}/{name} deletion"
                    );
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            if let Some(volume) = deletion.volume {
                let verifier = config
                    .reclaim_verifier
                    .as_deref()
                    .context("no backend reclamation verifier")?;
                command(
                    verifier,
                    &[
                        &volume,
                        deletion.claim_uid.as_deref().context("missing PVC UID")?,
                    ],
                    None,
                )
                .await?;
            }
        }
        return Ok(None);
    }
    ensure!(
        config
            .capacity
            .profiles
            .contains(&task.deployment.package.profile),
        "Workload Profile no longer supported"
    );
    let class = config
        .capacity
        .storage_class
        .as_deref()
        .context("missing StorageClass")?;
    let class_object = kube_get(config, "storageclass", class)
        .await?
        .context("StorageClass does not exist")?;
    ensure!(
        class_object["reclaimPolicy"] == "Delete",
        "StorageClass must reclaim underlying storage"
    );
    let labels = json!({"actrium.io/asp-service":task.service_id.to_string()});
    let profile = &task.deployment;
    let prior_statefulset = kube_get(config, "statefulset", &name).await?;
    let generation = if task.action == Action::Restart {
        task.revision.to_string()
    } else {
        prior_statefulset
            .as_ref()
            .and_then(|value| {
                value
                    .pointer("/spec/template/metadata/annotations/actrium.io~1restart")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "0".into())
    };
    let image = config
        .runtime_image
        .as_deref()
        .context("missing runtime image")?;
    let architecture = match config.capacity.architecture.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut configuration = json!({
        "deployment.json": STANDARD.encode(serde_json::to_vec(&runtime_deployment(config, task))?),
        "asp-ca.pem": STANDARD.encode(fs::read(&config.ca_certificate)?),
    });
    if let Some(key) = task.realm_client.as_ref() {
        configuration["realm-client.json"] = STANDARD.encode(serde_json::to_vec(key)?).into();
    }
    let is_oci = profile.package.profile == "actr.container/1";
    let mut staging_limit = actr_pack::MAX_UNPACKED_BYTES;
    if is_oci {
        let source = config
            .oci_template
            .as_ref()
            .context("missing OCI host configuration")?;
        let raw = fs::read_to_string(source)?;
        let template: toml::Table = toml::from_str(&raw)?;
        if let Some(value) = template.get("max-unpack-bytes") {
            staging_limit = staging_limit.min(u64::try_from(
                value.as_integer().context("invalid max-unpack-bytes")?,
            )?);
        }
        configuration["oci-host.toml"] = STANDARD.encode(raw).into();
    }
    let mut pod_spec = json!({
        "automountServiceAccountToken": false,
        "hostAliases": config.workload_host_aliases,
        "nodeSelector": {"kubernetes.io/arch": architecture},
        "securityContext": {"runAsNonRoot": true, "runAsUser": 10001, "fsGroup": 10001, "fsGroupChangePolicy": "OnRootMismatch"},
        "containers": [{
            "name": "workload", "image": image, "command": ["/usr/local/bin/asp-agent"],
            "args": ["workload", "--deployment", "/config/deployment.json", "--state", "/state"],
            "env": [{"name": "ASP_WORKLOAD_READY_FILE", "value": "/tmp/asp-ready-actor"}],
            "securityContext": {
                "allowPrivilegeEscalation": false,
                "readOnlyRootFilesystem": true,
                "capabilities": {"drop": ["ALL"]},
                "seccompProfile": {"type": "RuntimeDefault"}
            },
            "resources": {
                "requests": {
                    "cpu": format!("{}m", profile.cpu_millis),
                    "memory": profile.memory_bytes.to_string(),
                    "ephemeral-storage": profile.storage_bytes.to_string()
                },
                "limits": {
                    "cpu": format!("{}m", profile.cpu_millis),
                    "memory": profile.memory_bytes.to_string(),
                    "ephemeral-storage": profile.storage_bytes.to_string()
                }
            },
            "readinessProbe": {"exec": {"command": ["/usr/local/bin/asp-agent", "ready", "--ready-file", "/tmp/asp-ready-actor"]}},
            "volumeMounts": [
                {"name": "state", "mountPath": "/state"},
                {"name": "config", "mountPath": "/config", "readOnly": true},
                {"name": "tmp", "mountPath": "/tmp"}
            ]
        }],
        "volumes": [
            {"name": "state", "persistentVolumeClaim": {"claimName": name}},
            {"name": "config", "secret": {"secretName": name, "defaultMode": 288}},
            {"name": "tmp", "emptyDir": {}}
        ]
    });
    if is_oci {
        let oci = config
            .kubernetes_oci
            .as_ref()
            .context("missing Kubernetes OCI configuration")?;
        let staging_size = profile
            .memory_bytes
            .min(profile.storage_bytes)
            .min(staging_limit);
        pod_spec["nodeSelector"]["kubernetes.io/hostname"] = json!(oci.node_hostname);
        pod_spec["securityContext"]["runAsNonRoot"] = json!(false);
        pod_spec["securityContext"]["runAsUser"] = json!(0);
        let workload = &mut pod_spec["containers"][0];
        workload["image"] = json!(oci.image);
        workload["command"] = json!(["/bin/sh", "/oci-bootstrap/bootstrap.sh"]);
        workload["args"] = json!(["/config/deployment.json", "/state"]);
        workload["env"]
            .as_array_mut()
            .context("missing container env")?
            .push(json!({"name": "ASP_OCI_STAGING_SIZE", "value": staging_size.to_string()}));
        workload["securityContext"] = json!({
            "allowPrivilegeEscalation": false,
            "capabilities": {"drop": ["ALL"], "add": ["SYS_ADMIN", "CHOWN", "SETUID", "SETGID", "SETPCAP", "DAC_OVERRIDE"]},
            "appArmorProfile": {"type": "Localhost", "localhostProfile": oci.apparmor_profile},
            "seccompProfile": {"type": "Unconfined"}
        });
        workload["readinessProbe"] = json!({
            "exec": {
                "command": [
                    "/usr/bin/setpriv", "--reuid", "10001", "--regid", "10001",
                    "--clear-groups", "--no-new-privs", "--bounding-set=-all",
                    "/usr/local/bin/asp-agent", "ready", "--ready-file", "/tmp/asp-ready-actor"
                ]
            }
        });
        workload["volumeMounts"]
            .as_array_mut()
            .context("missing volume mounts")?
            .retain(|mount| mount["name"] != "tmp");
        workload["volumeMounts"]
            .as_array_mut()
            .context("missing volume mounts")?
            .push(
                json!({"name": "oci-bootstrap", "mountPath": "/oci-bootstrap", "readOnly": true}),
            );
        pod_spec["volumes"]
            .as_array_mut()
            .context("missing volumes")?
            .retain(|volume| volume["name"] != "tmp");
        pod_spec["volumes"].as_array_mut().context("missing volumes")?.push(
            json!({"name": "oci-bootstrap", "configMap": {"name": oci.bootstrap_config_map, "items": [{"key": "bootstrap.sh", "path": "bootstrap.sh"}]}}),
        );
    }
    let secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": name, "labels": labels},
        "data": configuration
    });
    kube(
        config,
        &[
            "apply",
            "--server-side",
            "--field-manager=asp-agent",
            "--force-conflicts",
            "-f",
            "-",
        ],
        Some(serde_json::to_vec(&secret)?),
    )
    .await?;
    let objects = json!({"apiVersion":"v1","kind":"List","items":[
    {"apiVersion":"v1","kind":"Service","metadata":{"name":name,"labels":labels},"spec":{"clusterIP":"None","selector":labels,"ports":[{"name":"placeholder","port":9}]}},
    {"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":name,"labels":labels},"spec":{"accessModes":["ReadWriteOnce"],"storageClassName":class,"resources":{"requests":{"storage":profile.storage_bytes.to_string()}}}},
    {"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":name,"labels":labels},"spec":{
        "replicas":1,"serviceName":name,"selector":{"matchLabels":labels},"template":{
            "metadata":{"labels":labels,"annotations":{"actrium.io/restart":generation,"actrium.io/asp-revision":task.revision.to_string(),"actrium.io/asp-operation":task.operation_id.to_string()}},
            "spec": pod_spec
        }}}]});
    kube(
        config,
        &["apply", "-f", "-"],
        Some(serde_json::to_vec(&objects)?),
    )
    .await?;
    let journal = config
        .state
        .join("journal")
        .join(format!("{}.deletion", task.service_id));
    if let Ok(Some(claim)) = kube_get(config, "pvc", &name).await {
        if let Some(uid) = claim["metadata"]["uid"].as_str() {
            let deletion = Deletion {
                volume: claim["spec"]["volumeName"].as_str().map(str::to_owned),
                claim_uid: Some(uid.into()),
            };
            let _ = private_write(&journal, &serde_json::to_vec(&deletion)?);
        }
    }
    let start_result: Result<Option<String>> = async {
        let rollout = if is_oci {
            OCI_ROLLOUT_TIMEOUT
        } else {
            PACKAGE_DOWNLOAD_TIMEOUT + ROLLOUT_TIMEOUT
        };
        kube_with_timeout(
            config,
            &[
                "rollout",
                "status",
                &format!("statefulset/{name}"),
                &format!("--timeout={}s", rollout.as_secs()),
            ],
            None,
            rollout + Duration::from_secs(30),
        )
        .await?;
        let before = kube_get(config, "pod", &pod)
            .await?
            .context("running Pod is missing")?;
        let identity =
            ready_pod_identity(&before, task.service_id, task.revision, task.operation_id)?;
        let exec_args: Vec<&str> = if is_oci {
            vec![
                "exec",
                &pod,
                "-c",
                "workload",
                "--",
                "/usr/bin/setpriv",
                "--reuid",
                "10001",
                "--regid",
                "10001",
                "--clear-groups",
                "--no-new-privs",
                "--bounding-set=-all",
                "/usr/local/bin/asp-agent",
                "read-id",
                "--ready-file",
                "/tmp/asp-ready-actor",
            ]
        } else {
            vec![
                "exec",
                &pod,
                "-c",
                "workload",
                "--",
                "/usr/local/bin/asp-agent",
                "read-id",
                "--ready-file",
                "/tmp/asp-ready-actor",
            ]
        };
        let bytes = kube(config, &exec_args, None).await?;
        let actor = String::from_utf8(bytes)?.trim().to_owned();
        actr_protocol::ActrId::from_string_repr(&actor)?;
        let after = kube_get(config, "pod", &pod)
            .await?
            .context("running Pod disappeared")?;
        ensure!(
            ready_pod_identity(&after, task.service_id, task.revision, task.operation_id)?
                == identity,
            "Pod changed while reading readiness"
        );
        let claim = kube_get(config, "pvc", &name)
            .await?
            .context("running workload has no PVC")?;
        let deletion = Deletion {
            volume: Some(
                claim["spec"]["volumeName"]
                    .as_str()
                    .context("running PVC is unbound")?
                    .into(),
            ),
            claim_uid: Some(
                claim["metadata"]["uid"]
                    .as_str()
                    .context("running PVC has no UID")?
                    .into(),
            ),
        };
        private_write(&journal, &serde_json::to_vec(&deletion)?)?;
        Ok(Some(actor))
    }
    .await;
    if start_result.is_err() && prior_statefulset.is_none() {
        let _ = kube(
            config,
            &["scale", "statefulset", &name, "--replicas=0"],
            None,
        )
        .await;
    }
    start_result
}

async fn download_client_for(
    url: &Url,
    asp_origin: Option<&str>,
    asp_ca: Option<&Path>,
    timeout: Duration,
) -> Result<Client> {
    let matches_asp = asp_origin.is_some_and(|origin| origin == url.origin().ascii_serialization());
    if matches_asp {
        let mut builder = Client::builder()
            .use_rustls_tls()
            .https_only(true)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(ca) = asp_ca {
            let pem = fs::read(ca)?;
            if !pem.is_empty() {
                for cert in reqwest::Certificate::from_pem_bundle(&pem)? {
                    builder = builder.add_root_certificate(cert);
                }
            }
        }
        return Ok(builder.build()?);
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let (domain, addresses) = match url.host() {
        Some(url::Host::Domain(domain)) => {
            let mut addresses: Vec<IpAddr> = tokio::net::lookup_host((domain, port))
                .await
                .with_context(|| format!("DNS lookup of {domain} failed"))?
                .map(|addr| addr.ip())
                .collect();
            addresses.sort_unstable();
            addresses.dedup();
            (domain, addresses)
        }
        _ => anyhow::bail!("package href must use a DNS domain name"),
    };
    ensure!(
        !addresses.is_empty(),
        "package host {domain} has no address records"
    );
    let allowed = |ip: IpAddr| {
        #[cfg(test)]
        if ip.is_loopback() {
            return true;
        }
        !actr_protocol::uri::is_forbidden_address(ip)
    };
    ensure!(
        addresses.iter().all(|ip| allowed(*ip)),
        "package host {domain} resolves to a non-public address"
    );
    let resolved: Vec<SocketAddr> = addresses
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect();
    Ok(Client::builder()
        .use_rustls_tls()
        .https_only(true)
        .no_proxy()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(domain, &resolved)
        .build()?)
}

struct PackageDownloadTrust<'a> {
    client: Option<&'a Client>,
    asp_origin: Option<&'a str>,
    asp_ca: Option<&'a Path>,
}

async fn download_with_trust(
    trust: PackageDownloadTrust<'_>,
    href: &str,
    path: &Path,
    limit: u64,
    timeout: Duration,
    artifact: &Artifact,
    profile: &str,
) -> Result<()> {
    let url = Url::parse(href)?;
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
        "package href must use credential-free HTTPS"
    );
    let owned_client;
    let client = match trust.client {
        Some(client) => client,
        None => {
            owned_client =
                download_client_for(&url, trust.asp_origin, trust.asp_ca, timeout).await?;
            &owned_client
        }
    };
    let response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await?
        .error_for_status()?;
    let staged = stage_download(response, path, limit).await?;
    verify_artifact(staged.path(), artifact, Some(profile))
        .context("downloaded Service package failed verification")?;
    staged.persist(path)?;
    Ok(())
}

async fn stage_download(
    mut response: reqwest::Response,
    path: &Path,
    limit: u64,
) -> Result<tempfile::NamedTempFile> {
    ensure!(
        response.content_length().is_none_or(|len| len <= limit),
        "package exceeds download limit"
    );
    let directory = path.parent().context("invalid package location")?;
    let staged = tempfile::NamedTempFile::new_in(directory)?;
    let mut file = tokio::fs::File::from_std(staged.reopen()?);
    let mut total = 0u64;
    while let Some(chunk) = response.chunk().await? {
        total = total
            .checked_add(chunk.len() as u64)
            .context("package size overflow")?;
        ensure!(total <= limit, "package exceeds download limit");
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    drop(file);
    Ok(staged)
}

async fn cache_package_with_trust(
    trust: PackageDownloadTrust<'_>,
    state: &Path,
    href: &str,
    artifact: &Artifact,
    profile: &str,
    limit: u64,
    timeout: Duration,
) -> Result<PathBuf> {
    validate_digest(&artifact.sha256)?;
    let directory = state.join("packages");
    fs::create_dir_all(&directory)?;
    let target = directory.join(format!("{}.actr", artifact.sha256));
    if fs::metadata(&target).is_ok_and(|m| m.len() <= limit)
        && verify_artifact(&target, artifact, Some(profile)).is_ok()
    {
        return Ok(target);
    }
    let legacy = state.join("echo.actr");
    if fs::metadata(&legacy).is_ok_and(|m| m.len() <= limit)
        && verify_artifact(&legacy, artifact, Some(profile)).is_ok()
    {
        fs::rename(&legacy, &target).context("migrate the verified Service package")?;
        return Ok(target);
    }
    download_with_trust(trust, href, &target, limit, timeout, artifact, profile).await?;
    Ok(target)
}

#[cfg(test)]
async fn cache_package(
    client: &Client,
    state: &Path,
    href: &str,
    artifact: &Artifact,
    profile: &str,
    limit: u64,
    timeout: Duration,
) -> Result<PathBuf> {
    cache_package_with_trust(
        PackageDownloadTrust {
            client: Some(client),
            asp_origin: None,
            asp_ca: None,
        },
        state,
        href,
        artifact,
        profile,
        limit,
        timeout,
    )
    .await
}

fn oci_configuration(
    path: &Path,
    package_sha256: &str,
    archive_budget: u64,
) -> Result<(toml::Table, actr_config::OciRuntimeConfig)> {
    let mut template: toml::Table = toml::from_str(&fs::read_to_string(path)?)?;
    template.insert("package-sha256".into(), package_sha256.into());
    let mut config: actr_config::OciRuntimeConfig =
        toml::Value::Table(template.clone()).try_into()?;
    // Apply the same effective limits to the downloader and the generated
    // Hyper configuration, even when the host supplied larger overrides.
    config.max_package_bytes = config
        .max_package_bytes
        .min(archive_budget)
        .min(actr_pack::MAX_ARCHIVE_BYTES);
    config.max_unpack_bytes = config.max_unpack_bytes.min(actr_pack::MAX_UNPACKED_BYTES);
    for (name, limit) in [
        ("max-package-bytes", config.max_package_bytes),
        ("max-unpack-bytes", config.max_unpack_bytes),
    ] {
        ensure!(limit > 0, "{name} must be positive");
        template.insert(name.into(), i64::try_from(limit)?.into());
    }
    Ok((template, config))
}

// Restrict the instance copy of the OCI template to the signed network scope.
// Do not widen filesystem, IPC, data or resource permissions.
fn configure_oci_network(
    oci: &mut actr_config::OciRuntimeConfig,
    egress: &actr_protocol::managed_egress::ManagedActrEgress,
) {
    use actr_config::OciHttpsGrant;
    oci.allowed_capabilities
        .retain(|cap| !matches!(cap.as_str(), "net.https" | "net.http"));
    oci.https.clear();
    for (alias, url) in &egress.public_https {
        oci.https.push(OciHttpsGrant {
            query_policy_sha256: None,
            alias: alias.clone(),
            url: url.clone(),
            method: "GET".into(),
            data_classes: vec!["public".into()],
            allow_stream: false,
            bearer_token_env: None,
            stream_binding: None,
        });
    }
    for (alias, terminal) in &egress.http_terminals {
        oci.https.push(OciHttpsGrant {
            query_policy_sha256: terminal.query_policy_sha256.clone(),
            alias: alias.clone(),
            url: terminal.url.clone(),
            method: terminal.method.clone(),
            data_classes: terminal.data_classes.clone(),
            allow_stream: false,
            bearer_token_env: None,
            stream_binding: None,
        });
    }
    for (alias, stream) in &egress.streaming_https {
        oci.https.push(OciHttpsGrant {
            query_policy_sha256: None,
            alias: alias.clone(),
            url: stream.url.clone(),
            method: stream.method.clone(),
            data_classes: stream.data_classes.clone(),
            allow_stream: true,
            bearer_token_env: stream.bearer_token_env.clone(),
            stream_binding: stream.stream_binding,
        });
    }
    for (scheme, capability) in [("https://", "net.https"), ("http://", "net.http")] {
        if oci.https.iter().any(|grant| grant.url.starts_with(scheme)) {
            oci.allowed_capabilities.push(capability.into());
        }
    }
}

async fn workload(
    runtime_deployment: RuntimeDeployment<Deployment>,
    state: &Path,
    actr: &Path,
    source: &Path,
    systemd_notify: bool,
    ready: PathBuf,
    fuel: WorkloadFuelArgs,
) -> Result<()> {
    let RuntimeDeployment {
        workload_revision,
        operation_id,
        asp_url,
        mut deployment,
    } = runtime_deployment;
    let mut acl = None;
    let mut verifier = None;
    ensure!(
        !deployment.generate_peer_acl || deployment.realm_profile.is_some(),
        "peer ACL generation requires a signed Realm Profile"
    );
    if let Some(document) = &deployment.realm_profile {
        use actr_protocol::app_profile::{AppProfile, AppStatus, MembershipMode};
        // The mutually authenticated ASP verified the signature before persisting this task.
        let profile: AppProfile = serde_json::from_str(document)?;
        ensure!(
            profile.app.name == deployment.realm
                && profile.sequence == deployment.profile_sequence
                && profile.app.status == AppStatus::Active,
            "deployment does not match the signed Realm Profile"
        );
        let selection = profile
            .selection
            .as_ref()
            .context("signed Realm Profile has no packages")?;
        let service = &deployment.package.service;
        let matches: Vec<_> = selection
            .packages
            .iter()
            .filter(|(reference, _)| {
                **reference != selection.front_package
                    && deployment
                        .package_ref
                        .as_ref()
                        .is_none_or(|selected| selected == *reference)
            })
            .filter(|(_, package)| {
                package.fixed_digest() == Some(service.sha256.as_str())
                    && package.r#type == service.actor_type
            })
            .collect();
        ensure!(
            matches.len() == 1,
            "signed Realm Profile must uniquely select this Service"
        );
        let (reference, package) = matches[0];
        if deployment.generate_peer_acl {
            let peers: BTreeSet<_> = selection
                .packages
                .iter()
                .filter(|(peer, entry)| {
                    *peer != reference
                        && (package.dependencies.values().any(|target| target == *peer)
                            || entry
                                .dependencies
                                .values()
                                .any(|target| target == reference))
                })
                .map(|(_, entry)| &entry.r#type)
                .collect();
            acl = Some(json!({"rules": peers.into_iter().map(|peer| {
                json!({"permission":"allow","type":peer,"realm":"self"})
            }).collect::<Vec<_>>() }));
        }
        ensure!(
            package.dependencies.len() == deployment.dependencies.len()
                && package.dependencies.iter().all(|(alias, reference)| {
                    selection.packages.get(reference).is_some_and(|target| {
                        deployment.dependencies.get(alias).is_some_and(|binding| {
                            target.fixed_digest() == Some(binding.package_sha256.as_str())
                                && target.r#type == binding.actr_type
                                && actr_protocol::ActrId::from_string_repr(&binding.target)
                                    .is_ok_and(|id| id.realm == deployment.realm)
                        })
                    })
                }),
            "managed dependency bindings do not match the signed Profile"
        );
        verifier = actr_protocol::verifier::VerifierBinding::from_profile(&profile);
        deployment.issuer = profile.issuer.url;
        deployment.signaling = profile
            .provider
            .signaling
            .into_iter()
            .min_by_key(|endpoint| endpoint.priority)
            .context("Realm Profile has no signaling endpoint")?
            .url;
        deployment.ice_urls = profile
            .provider
            .ice
            .into_iter()
            .flat_map(|endpoint| endpoint.urls)
            .collect();
        deployment.service_href = package.href.clone();
        deployment.open_join = profile.policy.membership == MembershipMode::Open;
    }
    fs::create_dir_all(state)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state.join("workload.lock"))?;
    lock.try_lock()
        .context("another Workload already owns its durable state")?;
    if ready.exists() {
        fs::remove_file(&ready)?;
    }
    let asp_ca = source.join("asp-ca.pem");
    let asp_ca = asp_ca.exists().then_some(asp_ca.as_path());
    let mut oci_settings = if deployment.package.profile == "actr.container/1" {
        Some(oci_configuration(
            &source.join("oci-host.toml"),
            &deployment.package.service.sha256,
            deployment.storage_bytes,
        )?)
    } else {
        None
    };
    let service_limit = oci_settings.as_ref().map_or(
        actr_pack::MAX_ARCHIVE_BYTES.min(deployment.storage_bytes),
        |(_, config)| config.max_package_bytes,
    );
    let local = Url::parse(&deployment.service_href)
        .ok()
        .is_some_and(|url| url.path().starts_with(asp_protocol::prepositioned::PREFIX));
    ensure!(
        local == deployment.pool_package_file.is_some(),
        "missing or unexpected local package binding"
    );
    let package_path = if let Some(filename) = &deployment.pool_package_file {
        ensure!(
            deployment.service_href.ends_with(&format!(
                "{}{}",
                asp_protocol::prepositioned::PREFIX,
                deployment.package.service.sha256
            )),
            "local package identity mismatch"
        );
        prepositioned::stage(
            Path::new(prepositioned::ROOT),
            state,
            filename,
            &deployment,
            service_limit,
        )?
    } else {
        cache_package_with_trust(
            PackageDownloadTrust {
                client: None,
                asp_origin: asp_url.as_deref(),
                asp_ca,
            },
            state,
            &deployment.service_href,
            &deployment.package.service,
            &deployment.package.profile,
            service_limit,
            PACKAGE_DOWNLOAD_TIMEOUT,
        )
        .await?
    };
    let (stun, turn): (Vec<_>, Vec<_>) = deployment
        .ice_urls
        .iter()
        .partition(|url| url.starts_with("stun"));
    let mut config = json!({
        "edition":1, "package":{"path":package_path.strip_prefix(state)?},
        "deployment":{"realm":deployment.realm},
        "issuer_endpoint":{"url":deployment.issuer}, "signaling":{"url":deployment.signaling},
        "webrtc":{"stun_urls":stun,"turn_urls":turn},
        "discovery":{"visible":true},
        "trust":[{"kind":"static","pubkey_b64":deployment.package.service.public_key}]
    });
    if let Some(acl) = acl {
        config["acl"] = acl;
    }
    if deployment.package.profile == "actr.component/1" {
        let data = state.join("workload-data");
        fs::create_dir_all(&data)?;
        config["hyper"] = json!({"wasi_data_dir": data});
    }
    if !deployment.open_join {
        let configured_key = source.join("realm-client.json");
        let key_path = state.join("realm-client.json");
        let contents = fs::read_to_string(configured_key)?;
        let (key, _) = actr_protocol::realm_membership::RealmClientKeyFile::parse(&contents)?;
        ensure!(
            key.realm == deployment.realm && key.issuer == deployment.issuer,
            "managed client key belongs to another Realm"
        );
        private_write(&key_path, contents.as_bytes())?;
        config["deployment"]["realm_client_key"] = serde_json::to_value(key_path)?;
        // Open Join fetches its own signed Profile in actr run. Invited Services
        // use the Profile that the ASP verified for this deployment.
        if let Some(binding) = verifier {
            config["verifier"] = serde_json::to_value(binding)?;
        }
    }
    if matches!(
        deployment.package.profile.as_str(),
        "actr.component/1" | "actr.container/1"
    ) {
        // Only accept grants derived from this verified archive, including the
        // generated credential variable names. Never trust arbitrary env names.
        let digest = &deployment.package.service.sha256;
        let grants = asp_protocol::artifact::network_grants(
            &fs::File::open(&package_path)?,
            &deployment.workload_config,
            digest,
        )?;
        ensure!(
            deployment.public_https == grants.public_https
                && deployment.streaming_https == grants.streaming_https
                && deployment.http_terminals == grants.http_terminals,
            "managed network grants do not match the signed Service"
        );
        let egress = actr_protocol::managed_egress::ManagedActrEgress {
            realm: deployment.realm,
            source_sha256: digest.clone(),
            dependencies: deployment.dependencies,
            public_https: deployment.public_https,
            streaming_https: deployment.streaming_https,
            http_terminals: deployment.http_terminals,
        };
        if let Some((_, oci)) = &mut oci_settings {
            if deployment.pool_package_file.is_none() {
                oci.allowed_capabilities
                    .retain(|c| c != actr_pack::oci::GPU_CUDA);
            }
            configure_oci_network(oci, &egress);
        }
        config["hyper"]["egress"] = serde_json::to_value(egress)?;
    } else {
        ensure!(
            deployment.public_https.is_empty()
                && deployment.streaming_https.is_empty()
                && deployment.http_terminals.is_empty(),
            "managed network grants are not supported for native Workloads"
        );
    }
    if let Some((mut template, oci)) = oci_settings {
        template.insert(
            "allowed-capabilities".into(),
            toml::Value::try_from(&oci.allowed_capabilities)?,
        );
        template.insert("https".into(), toml::Value::try_from(&oci.https)?);
        template.insert(
            "memory-limit-bytes".into(),
            oci.memory_limit_bytes
                .min(i64::try_from(deployment.memory_bytes)?)
                .into(),
        );
        if let Some(data) = &oci.data {
            fs::create_dir_all(state.join(&data.path))?;
        }
        config["hyper"]["oci"] = serde_json::to_value(template)?;
    }
    if let Some(ceiling) = fuel.wasm_max_fuel_per_invocation {
        config["hyper"]["wasm_max_fuel_per_invocation"] = json!(ceiling);
    }
    if let Some(interval) = fuel.wasm_fuel_yield_interval {
        config["hyper"]["wasm_fuel_yield_interval"] = json!(interval);
    }
    if !deployment.workload_config.is_empty() {
        config["hyper"]["workload_config"] = serde_json::to_value(&deployment.workload_config)?;
    }
    let config_path = state.join("actr.toml");
    private_write(&config_path, toml::to_string(&config)?.as_bytes())?;
    let mut runtime = Command::new(actr);
    runtime
        .arg("run")
        .arg("--config")
        .arg(&config_path)
        .arg("--hyper-dir")
        .arg(state.join("hyper"))
        .arg("--managed-ready-file")
        .arg(&ready)
        .env_remove("NOTIFY_SOCKET")
        .env_remove("CREDENTIALS_DIRECTORY")
        .kill_on_drop(true);
    if let Some(fuel) = fuel.wasm_fuel_per_invocation {
        runtime
            .arg("--wasm-fuel-per-invocation")
            .arg(fuel.to_string());
    }
    let hyper = state.join("hyper");
    restore_private_key_permissions(&hyper.join("storage/actr-keys"))?;
    if deployment.open_join {
        restore_private_key_permissions(&hyper.join("open-service-clients"))?;
        runtime.arg("--open-join");
    }
    let mut child = runtime.spawn()?;
    let timeout = if deployment.package.profile == "actr.container/1" {
        OCI_READINESS_TIMEOUT
    } else {
        Duration::from_secs(115)
    };
    let start = tokio::time::Instant::now() + timeout;
    loop {
        if read_actr_id(&ready).is_ok() {
            if systemd_notify {
                notify_systemd_ready(workload_revision, operation_id)?;
            }
            break;
        }
        if let Some(status) = child.try_wait()? {
            return Err(anyhow!("Actr Hyper exited before readiness: {status}"));
        }
        ensure!(
            tokio::time::Instant::now() < start,
            "Actr Hyper readiness timed out"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut ready_sync = tokio::time::interval(Duration::from_secs(1));
    ready_sync.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reported_ready = true;
    #[cfg(unix)]
    let status = loop {
        tokio::select! {
            status = child.wait() => break Some(status?),
            _ = ready_sync.tick(), if systemd_notify => {
                let now_ready = read_actr_id(&ready).is_ok();
                if now_ready != reported_ready {
                    reported_ready = now_ready;
                    let _ = notify_systemd_status(now_ready, workload_revision, operation_id);
                }
            }
            _ = terminate.recv() => {
                if let Some(pid) = child.id() {
                    if let Ok(pid) = libc::pid_t::try_from(pid) {
                        // Safety: `pid` is the live child PID owned by this process and not yet reaped.
                        unsafe {
                            libc::kill(pid, libc::SIGTERM);
                        }
                    }
                }
                if tokio::time::timeout(Duration::from_secs(10), child.wait()).await.is_err() {
                    child.kill().await?;
                }
                break None;
            }
        }
    };
    #[cfg(not(unix))]
    let status = Some(child.wait().await?);
    let _ = fs::remove_file(&ready);
    ensure!(
        status.is_none_or(|status| status.success()),
        "Actr Hyper exited unsuccessfully"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn vm_storage_is_observed_without_blocking_registration_or_teardown() -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Disk(AtomicU64, std::sync::Mutex<Vec<VmRequest>>);
        impl VmControl for Disk {
            fn storage_bytes(&self) -> Option<u64> {
                Some(self.0.load(Ordering::Relaxed))
            }
            fn invoke(
                &self,
                req: VmRequest,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>>
            {
                self.1.lock().unwrap().push(req);
                Box::pin(std::future::ready(Ok(Vec::new())))
            }
        }

        let root = tempfile::tempdir()?;
        let mut config: Config = serde_json::from_value(json!({
            "state": root.path(), "asp_url": "https://asp.example",
            "ca_certificate": root.path().join("ca.pem"),
            "capacity": {"backend":"vm", "architecture":"x86_64", "cpu_millis":1000,
                "profiles":[], "storage_bytes":0, "memory_bytes":1024}
        }))?;
        let disk = Arc::new(Disk(AtomicU64::new(0), Default::default()));
        config.vm_control = Some(disk.clone());
        let observed = config.enrollment_capacity();
        assert!(observed.profiles.is_empty());
        assert_eq!(observed.storage_bytes, 0);
        assert_eq!(capacity(&config).await?.storage_bytes, 0);
        config.capacity.storage_bytes = 8192;
        config.capacity.profiles.push("actr.container/1".into());
        // Zero free storage must keep advertised profiles intact so active
        // running workloads are not fenced during idle polls.
        disk.0.store(0, Ordering::Relaxed);
        let zero_free = config.enrollment_capacity();
        assert_eq!(zero_free.storage_bytes, 0);
        assert_eq!(zero_free.profiles, ["actr.container/1"]);
        let mut t: Task = serde_json::from_value(json!({
            "operation_id":Uuid::new_v4(), "service_id":Uuid::new_v4(),
            "pool_id":Uuid::new_v4(), "revision":1, "action":"start",
            "deployment":{
                "package":{"name":"svc", "profile":"actr.container/1",
                    "service":{"sha256":"a".repeat(64),"actor_type":"example.org/s@1.0.0",
                        "public_key":"","key_id":""}},
                "realm":"fixture@example.org", "issuer":"https://example.org", "ice_urls":[],
                "signaling":"wss://example.org", "service_href":"https://example.org",
                "open_join":false, "profile_sequence":1, "cpu_millis":1000,
                "memory_bytes":1024, "storage_bytes":4096
            }
        }))?;
        for (free, expected) in [(0, 0), (4095, 4095), (4096, 4096), (16384, 8192)] {
            disk.0.store(free, Ordering::Relaxed);
            assert_eq!(config.enrollment_capacity().storage_bytes, expected);
            assert_eq!(capacity(&config).await?.storage_bytes, expected);
            if expected >= t.deployment.storage_bytes {
                config.check_vm_storage(&t)?;
                continue;
            }
            for action in [Action::Start, Action::Restart] {
                t.action = action;
                let error = vm(&config, &t).await.unwrap_err();
                assert_eq!(error.to_string(), "insufficient VM storage for deployment");
            }
        }
        assert!(!root.path().join("services").exists());
        disk.0.store(0, Ordering::Relaxed);
        for action in [Action::Stop, Action::Delete] {
            t.action = action;
            assert!(vm(&config, &t).await?.is_none());
        }
        let service = t.service_id;
        assert_eq!(
            *disk.1.lock().unwrap(),
            [
                VmRequest::Stop { service },
                VmRequest::Stop { service },
                VmRequest::Clean { service }
            ]
        );
        Ok(())
    }

    #[test]
    fn host_limits_can_only_reduce_archive_and_unpack_budgets() -> Result<()> {
        use actr_pack::{MAX_ARCHIVE_BYTES, MAX_UNPACKED_BYTES};
        let state = tempfile::tempdir()?;
        let path = state.path().join("oci-host.toml");
        let template = r#"
            syd-oci="/bin/syd-oci"
            umoci="/bin/umoci"
            bubblewrap="/bin/bwrap"
            supervisor="/bin/supervisor"
            state-dir="/state"
            image-dir="/image"
            policy="/policy"
            cgroup-parent="/cgroup"
        "#;
        let digest = "ab".repeat(32);
        for (overrides, storage, archive, unpack) in [
            (
                String::new(),
                u64::MAX,
                MAX_ARCHIVE_BYTES,
                MAX_UNPACKED_BYTES,
            ),
            (String::new(), 1024, 1024, MAX_UNPACKED_BYTES),
            (
                format!(
                    "max-package-bytes={}\nmax-unpack-bytes={}",
                    MAX_ARCHIVE_BYTES + 1,
                    MAX_UNPACKED_BYTES + 1
                ),
                u64::MAX,
                MAX_ARCHIVE_BYTES,
                MAX_UNPACKED_BYTES,
            ),
            (
                "max-package-bytes=4096\nmax-unpack-bytes=8192".into(),
                5000,
                4096,
                8192,
            ),
        ] {
            fs::write(&path, format!("{template}{overrides}"))?;
            let (table, config) = oci_configuration(&path, &digest, storage)?;
            let generated: actr_config::OciRuntimeConfig = toml::Value::Table(table).try_into()?;
            for checked in [config, generated] {
                assert_eq!(checked.package_sha256, digest);
                assert_eq!(checked.max_package_bytes, archive);
                assert_eq!(checked.max_unpack_bytes, unpack);
            }
        }
        for overrides in ["max-package-bytes=0", "max-unpack-bytes=0"] {
            fs::write(&path, format!("{template}{overrides}"))?;
            assert!(oci_configuration(&path, &digest, u64::MAX).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn run_vm_rejects_non_vm_backend() -> Result<()> {
        struct Noop;
        impl VmControl for Noop {
            fn invoke(
                &self,
                _: VmRequest,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>>
            {
                Box::pin(std::future::ready(Ok(Vec::new())))
            }
        }

        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("agent.toml");
        fs::write(
            &config_path,
            format!(
                r#"
asp_url = "https://asp.example"
ca_certificate = "{}"
state = "{}"

[capacity]
backend = "macos"
architecture = "aarch64"
cpu_millis = 1000
memory_bytes = 1024
storage_bytes = 4096
profiles = ["actr.component/1"]
"#,
                dir.path().join("ca.pem").display(),
                dir.path().display(),
            ),
        )?;
        let err = run_vm(&config_path, Arc::new(Noop)).await.unwrap_err();
        assert_eq!(err.to_string(), "protected launcher requires a VM");
        Ok(())
    }

    #[tokio::test]
    async fn vm_control_dispatches_lifecycle_requests() -> Result<()> {
        struct Recorder {
            requests: std::sync::Mutex<Vec<VmRequest>>,
            status: Vec<u8>,
            ready: Vec<u8>,
        }
        impl VmControl for Recorder {
            fn invoke(
                &self,
                req: VmRequest,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>>
            {
                self.requests.lock().unwrap().push(req);
                let out = match req {
                    VmRequest::Status { .. } => self.status.clone(),
                    VmRequest::ReadReady { .. } => self.ready.clone(),
                    VmRequest::List
                    | VmRequest::Start { .. }
                    | VmRequest::Stop { .. }
                    | VmRequest::Clean { .. } => Vec::new(),
                };
                Box::pin(std::future::ready(Ok(out)))
            }
        }

        let root = tempfile::tempdir()?;
        let ca_path = root.path().join("ca.pem");
        fs::write(&ca_path, b"ca-cert")?;
        let mut config: Config = serde_json::from_value(json!({
            "state": root.path(),
            "asp_url": "https://asp.example",
            "ca_certificate": ca_path,
            "capacity": {
                "backend": "vm",
                "architecture": "x86_64",
                "cpu_millis": 1000,
                "profiles": ["actr.component/1"],
                "storage_bytes": 8192,
                "memory_bytes": 1024
            }
        }))?;
        let service = Uuid::new_v4();
        let operation_id = Uuid::new_v4();
        let revision = 2;
        let actr_id = actr_protocol::ActrId {
            realm: "fixture@example.org".into(),
            serial_number: 1,
        }
        .to_string_repr();
        let status = format!(
            "ActiveState=active\nSubState=running\nMainPID=42\nStatusText=ASP_WORKLOAD_READY {revision} {operation_id}\n"
        );
        let recorder = Arc::new(Recorder {
            requests: Default::default(),
            status: status.into_bytes(),
            ready: format!("{actr_id}\n").into_bytes(),
        });
        config.vm_control = Some(recorder.clone());

        let mut task: Task = serde_json::from_value(json!({
            "operation_id": operation_id,
            "service_id": service,
            "pool_id": Uuid::new_v4(),
            "revision": revision,
            "action": "start",
            "deployment": {
                "package": {
                    "name": "svc",
                    "profile": "actr.component/1",
                    "service": {
                        "sha256": "a".repeat(64),
                        "actor_type": "example.org/s@1.0.0",
                        "public_key": "",
                        "key_id": ""
                    }
                },
                "realm": "fixture@example.org",
                "issuer": "https://example.org",
                "ice_urls": [],
                "signaling": "wss://example.org",
                "service_href": "https://example.org",
                "open_join": false,
                "profile_sequence": 1,
                "cpu_millis": 1000,
                "memory_bytes": 1024,
                "storage_bytes": 4096
            }
        }))?;

        assert_eq!(vm(&config, &task).await?.as_deref(), Some(actr_id.as_str()));
        task.action = Action::Stop;
        assert!(vm(&config, &task).await?.is_none());
        task.action = Action::Delete;
        assert!(vm(&config, &task).await?.is_none());

        assert_eq!(
            *recorder.requests.lock().unwrap(),
            [
                VmRequest::Status { service },
                VmRequest::Start {
                    service,
                    operation_id,
                    revision,
                },
                VmRequest::Status { service },
                VmRequest::ReadReady {
                    service,
                    operation_id,
                    revision,
                },
                VmRequest::Status { service },
                VmRequest::Stop { service },
                VmRequest::Stop { service },
                VmRequest::Clean { service },
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn vm_control_stops_live_workload_before_restart_and_stale_start() -> Result<()> {
        struct Sequence {
            requests: std::sync::Mutex<Vec<VmRequest>>,
            statuses: std::sync::Mutex<std::collections::VecDeque<Vec<u8>>>,
            ready: Vec<u8>,
        }
        impl VmControl for Sequence {
            fn invoke(
                &self,
                req: VmRequest,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>>
            {
                self.requests.lock().unwrap().push(req);
                let out = match req {
                    VmRequest::Status { .. } => self
                        .statuses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_default(),
                    VmRequest::ReadReady { .. } => self.ready.clone(),
                    VmRequest::List
                    | VmRequest::Start { .. }
                    | VmRequest::Stop { .. }
                    | VmRequest::Clean { .. } => Vec::new(),
                };
                Box::pin(std::future::ready(Ok(out)))
            }
        }

        let root = tempfile::tempdir()?;
        let ca_path = root.path().join("ca.pem");
        fs::write(&ca_path, b"ca-cert")?;
        let mut config: Config = serde_json::from_value(json!({
            "state": root.path(),
            "asp_url": "https://asp.example",
            "ca_certificate": ca_path,
            "capacity": {
                "backend": "vm",
                "architecture": "x86_64",
                "cpu_millis": 1000,
                "profiles": ["actr.component/1"],
                "storage_bytes": 8192,
                "memory_bytes": 1024
            }
        }))?;
        let service = Uuid::new_v4();
        let operation_id = Uuid::new_v4();
        let stale_operation_id = Uuid::new_v4();
        let revision = 3;
        let actr_id = actr_protocol::ActrId {
            realm: "fixture@example.org".into(),
            serial_number: 2,
        }
        .to_string_repr();
        let fresh_status = format!(
            "ActiveState=active\nSubState=running\nMainPID=42\nStatusText=ASP_WORKLOAD_READY {revision} {operation_id}\n"
        );
        let stale_status = format!(
            "ActiveState=active\nSubState=running\nMainPID=41\nStatusText=ASP_WORKLOAD_READY 2 {stale_operation_id}\n"
        );
        let control = Arc::new(Sequence {
            requests: Default::default(),
            statuses: std::sync::Mutex::new(std::collections::VecDeque::from([
                // Restart: live even with matching identity -> must stop before start.
                fresh_status.as_bytes().to_vec(),
                fresh_status.as_bytes().to_vec(),
                fresh_status.as_bytes().to_vec(),
                // Start with stale pre-start status -> must stop before start.
                stale_status.into_bytes(),
                fresh_status.as_bytes().to_vec(),
                fresh_status.into_bytes(),
            ])),
            ready: format!("{actr_id}\n").into_bytes(),
        });
        config.vm_control = Some(control.clone());

        let mut task: Task = serde_json::from_value(json!({
            "operation_id": operation_id,
            "service_id": service,
            "pool_id": Uuid::new_v4(),
            "revision": revision,
            "action": "restart",
            "deployment": {
                "package": {
                    "name": "svc",
                    "profile": "actr.component/1",
                    "service": {
                        "sha256": "a".repeat(64),
                        "actor_type": "example.org/s@1.0.0",
                        "public_key": "",
                        "key_id": ""
                    }
                },
                "realm": "fixture@example.org",
                "issuer": "https://example.org",
                "ice_urls": [],
                "signaling": "wss://example.org",
                "service_href": "https://example.org",
                "open_join": false,
                "profile_sequence": 1,
                "cpu_millis": 1000,
                "memory_bytes": 1024,
                "storage_bytes": 4096
            }
        }))?;

        assert_eq!(vm(&config, &task).await?.as_deref(), Some(actr_id.as_str()));
        task.action = Action::Start;
        assert_eq!(vm(&config, &task).await?.as_deref(), Some(actr_id.as_str()));

        let expected_cycle = [
            VmRequest::Status { service },
            VmRequest::Stop { service },
            VmRequest::Start {
                service,
                operation_id,
                revision,
            },
            VmRequest::Status { service },
            VmRequest::ReadReady {
                service,
                operation_id,
                revision,
            },
            VmRequest::Status { service },
        ];
        let mut expected = expected_cycle.to_vec();
        expected.extend_from_slice(&expected_cycle);
        assert_eq!(*control.requests.lock().unwrap(), expected);
        Ok(())
    }

    #[tokio::test]
    async fn observe_workloads_lists_vm_units_via_vm_control() -> Result<()> {
        struct ListProvider {
            requests: std::sync::Mutex<Vec<VmRequest>>,
            units: Vec<u8>,
        }
        impl VmControl for ListProvider {
            fn invoke(
                &self,
                req: VmRequest,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>>
            {
                self.requests.lock().unwrap().push(req);
                let out = match req {
                    VmRequest::List => self.units.clone(),
                    _ => Vec::new(),
                };
                Box::pin(std::future::ready(Ok(out)))
            }
        }

        let root = tempfile::tempdir()?;
        let ca_path = root.path().join("ca.pem");
        fs::write(&ca_path, b"ca-cert")?;
        let mut config: Config = serde_json::from_value(json!({
            "state": root.path(),
            "asp_url": "https://asp.example",
            "ca_certificate": ca_path,
            "capacity": {
                "backend": "vm",
                "architecture": "x86_64",
                "cpu_millis": 1000,
                "profiles": ["actr.component/1"],
                "storage_bytes": 8192,
                "memory_bytes": 1024
            }
        }))?;
        let service = Uuid::new_v4();
        let operation_id = Uuid::new_v4();
        let units = format!(
            "Id=asp-workload@{service}.service\nActiveState=active\nSubState=running\nMainPID=77\nStatusText=ASP_WORKLOAD_READY 5 {operation_id}\n"
        );
        let provider = Arc::new(ListProvider {
            requests: Default::default(),
            units: units.into_bytes(),
        });
        config.vm_control = Some(provider.clone());

        let (tx, mut rx) = watch::channel(None);
        let handle = tokio::spawn(observe_workloads(Arc::new(config), tx));
        tokio::time::timeout(Duration::from_secs(5), rx.changed()).await??;
        let observations = rx.borrow().as_ref().expect("observation batch").1.clone();
        handle.abort();

        assert_eq!(*provider.requests.lock().unwrap(), [VmRequest::List]);
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].service_id, service);
        assert_eq!(observations[0].revision, 5);
        assert_eq!(observations[0].health, WorkloadHealth::Ready);
        assert_eq!(observations[0].reason, None);
        Ok(())
    }

    #[test]
    fn workload_accepts_only_nonzero_wasm_fuel() {
        let cli = Cli::try_parse_from([
            "asp-agent",
            "workload",
            "--deployment",
            "deployment.json",
            "--state",
            "state",
            "--wasm-fuel-per-invocation",
            "100000000",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Mode::Workload { fuel: WorkloadFuelArgs { wasm_fuel_per_invocation: Some(fuel), .. }, .. }
                if fuel.get() == 100_000_000
        ));
        assert!(
            Cli::try_parse_from([
                "asp-agent",
                "workload",
                "--deployment",
                "deployment.json",
                "--state",
                "state",
                "--wasm-fuel-per-invocation",
                "0",
            ])
            .is_err()
        );
    }

    #[test]
    fn workload_accepts_fuel_yields_independently_of_total_budget() {
        let base = [
            "asp-agent",
            "workload",
            "--deployment",
            "deployment.json",
            "--state",
            "state",
        ];
        for flag in [
            "--wasm-fuel-per-invocation",
            "--wasm-max-fuel-per-invocation",
        ] {
            let cli = Cli::try_parse_from(base.into_iter().chain([
                flag,
                "10000000000",
                "--wasm-fuel-yield-interval",
                "1000000",
            ]))
            .unwrap();
            assert!(matches!(
                cli.command,
                Mode::Workload {
                    fuel: WorkloadFuelArgs {
                        wasm_fuel_yield_interval: Some(1_000_000),
                        ..
                    },
                    ..
                }
            ));
        }
        assert!(
            Cli::try_parse_from(base.into_iter().chain(["--wasm-fuel-yield-interval", "0"]))
                .is_err()
        );
    }

    #[test]
    fn workload_accepts_a_positive_fuel_ceiling_or_a_fixed_budget() {
        let base = [
            "asp-agent",
            "workload",
            "--deployment",
            "deployment.json",
            "--state",
            "state",
        ];
        let cli = Cli::try_parse_from(
            base.into_iter()
                .chain(["--wasm-max-fuel-per-invocation", "100000000"]),
        )
        .unwrap();
        assert!(matches!(
            cli.command,
            Mode::Workload {
                fuel: WorkloadFuelArgs {
                    wasm_max_fuel_per_invocation: Some(100_000_000),
                    ..
                },
                ..
            }
        ));
        assert!(
            Cli::try_parse_from(
                base.into_iter()
                    .chain(["--wasm-max-fuel-per-invocation", "0",])
            )
            .is_err()
        );
        assert!(
            Cli::try_parse_from(base.into_iter().chain([
                "--wasm-max-fuel-per-invocation",
                "100000000",
                "--wasm-fuel-per-invocation",
                "100000000",
            ]))
            .is_err()
        );
    }

    fn native_package(version: &str) -> (Vec<u8>, Artifact) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use sha2::{Digest, Sha256};

        let key = ed25519_dalek::SigningKey::from_bytes(&[17; 32]);
        let mut manifest = actr_pack::ActrPackageManifest::from_toml(include_str!(
            "../tests/fixtures/registration-v2.toml"
        ))
        .unwrap();
        manifest.actr.version = version.into();
        manifest.workload.profile = "actr.native/1".into();
        manifest.workload.entry = "workload/echo.so".into();
        manifest.files[0].path = manifest.workload.entry.clone();
        manifest.files[0].media_type = "application/octet-stream".into();
        let bytes = actr_pack::pack_actr_package(&actr_pack::ActrPackOptions {
            manifest,
            payloads: [("workload/echo.so".into(), b"native fixture".to_vec())].into(),
            signing_key: key.clone(),
        })
        .unwrap();
        let public_key = key.verifying_key().to_bytes();
        let artifact = Artifact {
            sha256: hex::encode(Sha256::digest(&bytes)),
            actor_type: format!("v2-publisher.example/echo@{version}"),
            public_key: STANDARD.encode(public_key),
            key_id: actr_pack::compute_key_id(&public_key),
        };
        (bytes, artifact)
    }

    #[tokio::test]
    async fn signed_network_terminals_reach_the_runtime_without_an_egress_file() -> Result<()> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir()?;
        let state = dir.path();
        let mut manifest = actr_pack::ActrPackageManifest::from_toml(&format!(
            r#"{}
[workload.config]
url = {{type="string", required=true}}
endpoint = {{type="string", required=true}}
api_key = {{type="string", required=true, sensitive=true}}
[workload.http.search]
url_param = "url"
[workload.http.chat]
url_param = "endpoint"
credential_param = "api_key""#,
            include_str!("../tests/fixtures/registration-v2.toml")
        ))?;
        manifest.host.required_capabilities = vec!["net.https".into(), "net.http".into()];
        let contract = r#"
[privacy_contract]
schema_version = 2
release_id = "v2-publisher.example/echo@1.0.0"
[[privacy_contract.actr_role]]
role = "self"
actr_type = "v2-publisher.example/echo@1.0.0"
[[privacy_contract.terminal]]
source = "self"
alias = "weather"
url = "https://api.example.com/weather"
method = "GET"
data_classes = ["public"]
required = true
[[privacy_contract.terminal]]
source = "self"
alias = "model"
url = "https://api.example.com/events"
method = "POST"
data_classes = ["private"]
required = true
streaming = true
bearer = true
[[privacy_contract.terminal]]
source = "self"
alias = "chat"
scheme = "https"
destination = "deployment"
method = "POST"
data_classes = ["private"]
required = true
streaming = true
bearer = true
[[privacy_contract.terminal]]
source = "self"
alias = "search"
scheme = "http"
destination = "deployment"
method = "POST"
data_classes = ["public"]
required = true
"#;
        let path = actr_pack::egress::PRIVACY_CONTRACT_PATH;
        manifest.files.push(actr_pack::PackageFileEntry {
            path: path.into(),
            role: "contract".into(),
            media_type: "application/toml".into(),
            size: 0,
            sha256: "0".repeat(64),
        });
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let public = key.verifying_key().to_bytes();
        let bytes = actr_pack::pack_actr_package(&actr_pack::ActrPackOptions {
            payloads: [
                (manifest.workload.entry.clone(), vec![]),
                (path.into(), contract.as_bytes().to_vec()),
            ]
            .into(),
            manifest,
            signing_key: key,
        })?;
        let digest = hex::encode(Sha256::digest(&bytes));
        fs::create_dir(state.join("packages"))?;
        let file = state.join(format!("packages/{digest}.actr"));
        fs::write(&file, &bytes)?;
        let mut spec: Deployment = serde_json::from_value(json!({
            "realm":"test@example.org", "profile_sequence":1,"open_join":true,
            "package":{"name":"echo","profile":"actr.component/1","service":{
                "sha256":digest,"actor_type":"v2-publisher.example/echo@1.0.0",
                "key_id":actr_pack::compute_key_id(&public),"public_key":STANDARD.encode(public)
            }},
            "signaling":"wss://example.org/ws","issuer":"https://example.org/issuer","ice_urls":[],"service_href":"",
            "workload_config":{
                "url":"http://api.example.com/query",
                "endpoint":"https://chat.example.com/responses",
                "api_key":"fixture-credential"
            },
            "cpu_millis":500,"memory_bytes":536870912,"storage_bytes":1073741824,
        }))?;
        let grants = asp_protocol::artifact::network_grants(
            &fs::File::open(&file)?,
            &spec.workload_config,
            &digest,
        )?;
        spec.public_https = grants.public_https;
        spec.http_terminals = grants.http_terminals;
        spec.streaming_https = grants.streaming_https;
        let run = async |spec: &Deployment| -> Result<()> {
            let task = serde_json::from_value(serde_json::to_value(spec)?)?;
            workload(
                task,
                state,
                &state.join("missing-actr"),
                state,
                false,
                state.join("ready"),
                WorkloadFuelArgs::default(),
            )
            .await
        };
        let mut downgraded = spec.clone();
        downgraded
            .streaming_https
            .get_mut("chat")
            .unwrap()
            .stream_binding = None;
        assert!(
            run(&downgraded)
                .await
                .unwrap_err()
                .to_string()
                .contains("managed network grants")
        );
        let mut tampered = spec.clone();
        tampered
            .streaming_https
            .get_mut("model")
            .unwrap()
            .bearer_token_env = Some("UNRELATED".into());
        assert!(
            run(&tampered)
                .await
                .unwrap_err()
                .to_string()
                .contains("managed network grants")
        );
        assert!(!state.join("actr.toml").exists());
        let error = run(&spec).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::NotFound),
            "{error:#}"
        );
        let raw = actr_config::RuntimeRawConfig::from_file(state.join("actr.toml"))?;
        let grants = raw.hyper.unwrap().egress.unwrap();
        assert_eq!(grants.source_sha256, digest);
        assert_eq!(
            grants.public_https["weather"],
            "https://api.example.com/weather"
        );
        assert_eq!(
            grants.http_terminals["search"].url,
            "http://api.example.com/query"
        );
        use actr_protocol::managed_egress::StreamBinding;
        let bound = &grants.streaming_https["chat"];
        assert_eq!(bound.url, "https://chat.example.com/responses");
        assert_eq!(bound.stream_binding, Some(StreamBinding::UrlAndBearer));
        assert!(bound.bearer_token_env.is_none());
        assert!(!grants.http_terminals.contains_key("chat"));
        assert!(!serde_json::to_string(&grants)?.contains("fixture-credential"));
        let stream = &grants.streaming_https["model"];
        assert!(
            serde_json::to_value(stream)?
                .get("stream_binding")
                .is_none()
        );
        assert_eq!(stream.method, "POST");
        assert_eq!(stream.data_classes, ["private"]);
        assert!(
            stream
                .bearer_token_env
                .as_ref()
                .unwrap()
                .starts_with(&format!("ACTR_BEARER_{digest}_"))
        );
        let mut oci: actr_config::OciRuntimeConfig = toml::from_str(
            r#"
syd-oci = "syd-oci"
umoci = "umoci"
bubblewrap = "bwrap"
supervisor = "supervisor"
state-dir = "state"
image-dir = "images"
policy = "policy"
cgroup-parent = "parent"
package-sha256 = ""
allowed-capabilities = ["actr.receive", "fs.data.read-only"]
"#,
        )?;
        configure_oci_network(&mut oci, &grants);
        assert_eq!(oci.https.len(), 4);
        let streams: Vec<_> = oci.https.iter().filter(|rule| rule.allow_stream).collect();
        assert_eq!(streams.len(), 2);
        let model = streams.iter().find(|s| s.alias == "model").unwrap();
        assert_eq!(model.bearer_token_env, stream.bearer_token_env);
        let chat = streams.iter().find(|s| s.alias == "chat").unwrap();
        assert_eq!(chat.stream_binding, bound.stream_binding);
        assert!(chat.bearer_token_env.is_none());
        assert!(oci.allowed_capabilities.iter().any(|c| c == "net.http"));
        assert!(oci.allowed_capabilities.iter().any(|c| c == "net.https"));
        let mut none = grants;
        none.public_https.clear();
        none.streaming_https.clear();
        none.http_terminals.clear();
        configure_oci_network(&mut oci, &none);
        assert!(oci.https.is_empty());
        assert_eq!(
            oci.allowed_capabilities,
            ["actr.receive", "fs.data.read-only"]
        );
        assert!(!state.join("managed-egress.json").exists());
        Ok(())
    }

    #[tokio::test]
    async fn invited_workload_projects_the_profile_verifier_into_actr_toml() -> Result<()> {
        use actr_protocol::realm_membership::RealmClientKeyFile;

        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let cache = state.join("packages");
        fs::create_dir_all(&cache)?;
        let (bytes, artifact) = native_package("1.0.0");
        fs::write(cache.join(format!("{}.actr", artifact.sha256)), bytes)?;
        let vectors: Value = serde_json::from_str(include_str!(
            "../../../contracts/actr/test-vectors/app-profile.json"
        ))?;
        let mut profile = vectors["profiles"]["active"]["document"].clone();
        profile["packages"]["notes"]["sha256"] = json!(artifact.sha256);
        profile["packages"]["notes"]["type"] = json!(artifact.actor_type);
        let key = ed25519_dalek::SigningKey::from_bytes(&[13; 32]);
        let member = RealmClientKeyFile::new(
            profile["app"]["name"].as_str().unwrap(),
            profile["provider"]["id"].as_str().unwrap(),
            profile["issuer"]["url"].as_str().unwrap(),
            &key,
        );
        private_write(
            &dir.path().join("realm-client.json"),
            &serde_json::to_vec(&member)?,
        )?;
        let verifier = json!({
            "url": "https://provider.example/verifier/v1",
            "public_key": hex::encode(key.verifying_key().to_bytes()),
            "policy_digest": "ab".repeat(32),
        });
        for (membership, enabled) in [
            ("invite-only", true),
            ("invite-only", false),
            ("open", true),
        ] {
            profile["policy"]["membership"] = json!(membership);
            if enabled {
                profile["verifier"] = verifier.clone();
            } else {
                profile.as_object_mut().unwrap().remove("verifier");
            }
            let deployment = serde_json::from_value(json!({
                "realm": member.realm, "realm_profile": profile.to_string(),
                "profile_sequence": profile["sequence"], "open_join": false,
                "package": {"name": "echo", "profile": "actr.native/1", "service": artifact},
                "signaling": "", "issuer": "", "ice_urls": [], "service_href": "",
                "cpu_millis": 500, "memory_bytes": 536870912, "storage_bytes": 1073741824,
            }))?;
            // Stop at exec, after the real workload path writes the config.
            let err = workload(
                deployment,
                &state,
                &dir.path().join("missing-actr"),
                dir.path(),
                false,
                state.join("ready"),
                WorkloadFuelArgs::default(),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::NotFound
            );
            let config: actr_config::RuntimeRawConfig =
                toml::from_str(&fs::read_to_string(state.join("actr.toml"))?)?;
            if enabled && membership == "invite-only" {
                let binding = config.verifier.unwrap();
                assert_eq!(serde_json::to_value(binding.config)?, verifier);
                assert_eq!(
                    binding.profile_sequence,
                    profile["sequence"].as_u64().unwrap()
                );
            } else {
                assert!(config.verifier.is_none());
            }
        }
        Ok(())
    }

    pub(super) async fn tls_package_response(
        bytes: Vec<u8>,
        declared_length: usize,
        redirect: bool,
    ) -> (String, String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let certificate = cert.pem();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key.into())
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let Ok(mut stream) = tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(socket)
                .await
            else {
                // A client pinned to a different CA must abort the handshake.
                return;
            };
            let mut request = [0u8; 2048];
            let len = stream.read(&mut request).await.unwrap();
            assert!(len > 0);
            let request = std::str::from_utf8(&request[..len])
                .unwrap()
                .to_ascii_lowercase();
            assert!(!request.contains("authorization:") && !request.contains("cookie:"));
            let status = if redirect {
                "302 Found\r\nLocation: /other"
            } else {
                "200 OK"
            };
            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                declared_length
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            // A redirect or excessive Content-Length may close the stream early.
            if stream.write_all(&bytes).await.is_ok() {
                let _ = stream.shutdown().await;
            }
        });
        (
            certificate,
            format!("https://localhost:{}", address.port()),
            server,
        )
    }

    async fn package_server(
        bytes: Vec<u8>,
        declared_length: usize,
    ) -> (Client, String, tokio::task::JoinHandle<()>) {
        let (certificate, origin, server) =
            tls_package_response(bytes, declared_length, false).await;
        let client = Client::builder()
            .use_rustls_tls()
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_pem(certificate.as_bytes()).unwrap())
            .build()
            .unwrap();
        (client, format!("{origin}/package"), server)
    }

    #[tokio::test]
    async fn corrupt_cache_is_replaced_only_after_verified_download() {
        let dir = tempfile::tempdir().unwrap();
        let (old_bytes, old) = native_package("1.0.0");
        let (bytes, artifact) = native_package("1.0.1");
        let cache = dir.path().join("packages");
        fs::create_dir(&cache).unwrap();
        let old_path = cache.join(format!("{}.actr", old.sha256));
        let target = cache.join(format!("{}.actr", artifact.sha256));
        fs::write(&old_path, &old_bytes).unwrap();
        fs::write(&target, b"damaged").unwrap();

        let (client, url, server) = package_server(old_bytes.clone(), old_bytes.len()).await;
        assert!(
            cache_package(
                &client,
                dir.path(),
                &url,
                &artifact,
                "actr.native/1",
                1024 * 1024,
                Duration::from_secs(5)
            )
            .await
            .is_err()
        );
        server.await.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"damaged");
        assert_eq!(fs::read(&old_path).unwrap(), old_bytes);

        let (client, url, server) =
            package_server(bytes[..bytes.len() / 2].to_vec(), bytes.len()).await;
        assert!(
            cache_package(
                &client,
                dir.path(),
                &url,
                &artifact,
                "actr.native/1",
                1024 * 1024,
                Duration::from_secs(5),
            )
            .await
            .is_err()
        );
        server.await.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"damaged");

        let (client, url, server) = package_server(bytes.clone(), bytes.len()).await;
        let result = cache_package(
            &client,
            dir.path(),
            &url,
            &artifact,
            "actr.native/1",
            1024 * 1024,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(result, target);
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert_eq!(fs::read(old_path).unwrap(), old_bytes);

        let reused = cache_package(
            &client,
            dir.path(),
            "http://invalid",
            &artifact,
            "actr.native/1",
            1024 * 1024,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(reused, target);
    }

    #[tokio::test]
    async fn verified_legacy_package_is_migrated_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let (bytes, artifact) = native_package("1.0.0");
        fs::write(dir.path().join("echo.actr"), &bytes).unwrap();
        let client = Client::new();
        let target = cache_package(
            &client,
            dir.path(),
            "http://invalid",
            &artifact,
            "actr.native/1",
            1024 * 1024,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(
            target,
            dir.path()
                .join("packages")
                .join(format!("{}.actr", artifact.sha256))
        );
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert!(!dir.path().join("echo.actr").exists());
    }

    #[tokio::test]
    async fn damaged_or_old_packages_are_not_used_after_download_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (old_bytes, old) = native_package("1.0.0");
        let (_, current) = native_package("1.0.1");
        let cache = dir.path().join("packages");
        fs::create_dir(&cache).unwrap();
        let old_path = cache.join(format!("{}.actr", old.sha256));
        let target = cache.join(format!("{}.actr", current.sha256));
        fs::write(&old_path, &old_bytes).unwrap();
        fs::write(&target, b"damaged").unwrap();
        let error = cache_package(
            &Client::new(),
            dir.path(),
            "http://invalid",
            &current,
            "actr.native/1",
            1024 * 1024,
            Duration::from_secs(1),
        )
        .await;
        assert!(error.is_err());
        assert_eq!(fs::read(old_path).unwrap(), old_bytes);
        assert_eq!(fs::read(target).unwrap(), b"damaged");
    }

    #[tokio::test]
    async fn cached_package_must_match_profile_and_safe_digest() {
        let dir = tempfile::tempdir().unwrap();
        let (bytes, mut artifact) = native_package("1.0.0");
        let cache = dir.path().join("packages");
        fs::create_dir(&cache).unwrap();
        fs::write(cache.join(format!("{}.actr", artifact.sha256)), bytes).unwrap();
        let client = Client::new();
        assert!(
            cache_package(
                &client,
                dir.path(),
                "http://invalid",
                &artifact,
                "actr.component/1",
                1024 * 1024,
                Duration::from_secs(1),
            )
            .await
            .is_err()
        );
        artifact.sha256 = "../escape".into();
        assert!(
            cache_package(
                &client,
                dir.path(),
                "http://invalid",
                &artifact,
                "actr.native/1",
                1024 * 1024,
                Duration::from_secs(1),
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn pod_crash_or_termination_revokes_workload_readiness() {
        let id = Uuid::new_v4();
        let mut pod = json!({
            "metadata": {
                "name": format!("asp-{}-0", id.simple()),
                "labels": {"actrium.io/asp-service": id.to_string()},
                "annotations": {"actrium.io/asp-revision": "7"}
            },
            "status": {"conditions": [{"type": "Ready", "status": "True"}]}
        });
        let ready = observe_pod(&pod).unwrap();
        assert_eq!(
            (ready.service_id, ready.revision, ready.health),
            (id, 7, WorkloadHealth::Ready)
        );
        pod["metadata"]["deletionTimestamp"] = json!("2026-12-07T00:00:00Z");
        assert_eq!(observe_pod(&pod).unwrap().health, WorkloadHealth::NotReady);
        pod["metadata"]["deletionTimestamp"] = Value::Null;
        pod["status"]["conditions"][0]["status"] = json!("False");
        pod["status"]["containerStatuses"] = json!([{
            "name": "workload", "state": {"waiting": {"reason": "CrashLoopBackOff"}}
        }]);
        let crashed = observe_pod(&pod).unwrap();
        assert_eq!(crashed.health, WorkloadHealth::NotReady);
        assert_eq!(crashed.reason.as_deref(), Some("CrashLoopBackOff"));
    }

    #[test]
    fn pod_identity_requires_current_operation_and_running_container() {
        let service = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let mut pod = json!({
            "metadata": {
                "uid": "pod-uid",
                "name": format!("asp-{}-0", service.simple()),
                "labels": {"actrium.io/asp-service": service.to_string()},
                "annotations": {"actrium.io/asp-revision": "7", "actrium.io/asp-operation": operation.to_string()}
            },
            "status": {
                "conditions": [{"type": "Ready", "status": "True"}],
                "containerStatuses": [{"name": "workload", "ready": true, "containerID": "container-1", "restartCount": 0, "state": {"running": {}}}]
            }
        });
        let identity = ready_pod_identity(&pod, service, 7, operation).unwrap();
        assert!(ready_pod_identity(&pod, service, 8, operation).is_err());
        assert!(ready_pod_identity(&pod, service, 7, Uuid::new_v4()).is_err());
        pod["status"]["containerStatuses"][0]["restartCount"] = json!(1);
        assert_ne!(
            ready_pod_identity(&pod, service, 7, operation).unwrap(),
            identity
        );
        pod["status"]["containerStatuses"][0]["ready"] = json!(false);
        assert!(ready_pod_identity(&pod, service, 7, operation).is_err());
    }

    #[test]
    fn stale_startup_sample_cannot_override_readiness_or_hide_other_failures() {
        let (tx, mut rx) = watch::channel(None);
        let start = tokio::time::Instant::now();
        let sample = WorkloadObservation {
            service_id: Uuid::new_v4(),
            revision: 3,
            health: WorkloadHealth::NotReady,
            reason: Some("systemd unit is activating (start)".into()),
        };
        let other = WorkloadObservation {
            service_id: Uuid::new_v4(),
            ..sample.clone()
        };
        let mut completed = BTreeMap::from([((sample.service_id, sample.revision), start)]);
        // The scan was in flight when the task finished, and came back later.
        tx.send(Some((
            start - Duration::from_secs(1),
            vec![sample.clone(), other.clone()],
        )))
        .unwrap();
        let batch = fresh_observations(&mut rx, &mut completed);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].service_id, other.service_id);
        assert!(fresh_observations(&mut rx, &mut completed).is_empty());
        tx.send(Some((start + Duration::from_secs(1), vec![sample.clone()])))
            .unwrap();
        let batch = fresh_observations(&mut rx, &mut completed);
        assert_eq!(batch[0].service_id, sample.service_id);
        assert_eq!(batch[0].health, WorkloadHealth::NotReady);
        assert!(completed.is_empty());
    }

    #[test]
    fn systemd_restart_does_not_reuse_stale_ready_status() {
        let state = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let unit = format!(
            "Id=asp-workload@{id}.service\nMainPID=42\nStatusText=ASP_WORKLOAD_READY 3 {operation}"
        );
        let restarting = format!("{unit}\nActiveState=activating\nSubState=auto-restart");
        assert_eq!(
            observe_vm_unit(&restarting, state.path()).unwrap().health,
            WorkloadHealth::NotReady
        );
        let ready = format!("{unit}\nActiveState=active\nSubState=running");
        assert_eq!(
            observe_vm_unit(&ready, state.path()).unwrap().health,
            WorkloadHealth::Ready
        );
    }

    #[test]
    fn systemd_not_ready_status_reports_unhealthy_while_process_stays_up() {
        let state = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let unit = format!(
            "Id=asp-workload@{id}.service\nMainPID=42\nActiveState=active\nSubState=running\nStatusText=ASP_WORKLOAD_NOT_READY 3 {operation}"
        );
        let observed = observe_vm_unit(&unit, state.path()).unwrap();
        assert_eq!(observed.revision, 3);
        assert_eq!(observed.health, WorkloadHealth::NotReady);
        assert_eq!(
            observed.reason.as_deref(),
            Some("workload lost signaling reachability")
        );
    }

    #[test]
    fn k8s_resource_quantities_handle_fractional_scientific_and_sub_unit_suffixes() {
        assert_eq!(parse_k8s_cpu_millis("500m").unwrap(), 500);
        assert_eq!(parse_k8s_cpu_millis("1.5").unwrap(), 1500);
        assert_eq!(parse_k8s_cpu_millis("250000u").unwrap(), 250);
        assert_eq!(parse_k8s_cpu_millis("1000000n").unwrap(), 1);
        assert_eq!(parse_k8s_memory_bytes("1.5Gi").unwrap(), 1_610_612_736);
        assert_eq!(parse_k8s_memory_bytes("1e9").unwrap(), 1_000_000_000);
        assert_eq!(parse_k8s_memory_bytes("256Mi").unwrap(), 268_435_456);
    }

    #[cfg(unix)]
    #[test]
    fn read_actr_id_rejects_symlinks_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::write(&real, "1@echo@afp.example/1\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_actr_id(&link).is_err());

        let big = dir.path().join("big");
        fs::write(&big, "a".repeat(600)).unwrap();
        assert!(read_actr_id(&big).is_err());
    }

    #[tokio::test]
    async fn execute_reports_failed_instead_of_crashing_on_journal_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("journal")).unwrap();
        let service_id = Uuid::new_v4();
        let op_old = Uuid::new_v4();
        let op_new = Uuid::new_v4();
        fs::write(
            dir.path()
                .join("journal")
                .join(format!("{service_id}.json")),
            serde_json::to_vec(&Journal {
                revision: 5,
                report: Some(Report {
                    operation_id: op_old,
                    service_id,
                    revision: 5,
                    phase: Phase::Succeeded,
                    actr_id: None,
                    detail: "done".into(),
                }),
            })
            .unwrap(),
        )
        .unwrap();
        let config = Config {
            vm_control: None,
            asp_url: "https://asp.example/".parse().unwrap(),
            ca_certificate: dir.path().join("ca.pem"),
            state: dir.path().to_path_buf(),
            invitation_file: None,
            capacity: Capacity {
                backend: Backend::Vm,
                architecture: "amd64".into(),
                cpu_millis: 1000,
                memory_bytes: 1024 * 1024 * 1024,
                storage_bytes: 1024 * 1024 * 1024,
                profiles: vec![],
                storage_class: None,
                kubernetes: None,
            },
            namespace: None,
            runtime_image: None,
            reclaim_verifier: None,
            oci_template: None,
            kubernetes_oci: None,
            kubectl: None,
            workload_host_aliases: vec![],
            systemctl: "/bin/true".into(),
            #[cfg(target_os = "macos")]
            macos_actr: "/bin/true".into(),
        };
        let stale = Task {
            operation_id: op_new,
            service_id,
            pool_id: Uuid::new_v4(),
            revision: 4,
            action: Action::Start,
            realm_client: None,
            agent_redeems_invite: false,
            deployment: Deployment {
                realm: "r@example.com".into(),
                issuer: "https://issuer.example".into(),
                signaling: "wss://sig.example".into(),
                ice_urls: vec![],
                pool_package_file: None,
                service_href: "https://pub.example/s.actr".into(),
                open_join: true,
                package: asp_protocol::Package {
                    name: "acme/s@1".into(),
                    profile: "actr.component/1".into(),
                    service: Artifact {
                        sha256: "a".repeat(64),
                        actor_type: "acme/s@1".into(),
                        public_key: String::new(),
                        key_id: String::new(),
                    },
                    front: None,
                    publisher_id: None,
                },
                profile_sequence: 1,
                realm_profile: None,
                package_ref: None,
                generate_peer_acl: false,
                dependencies: BTreeMap::new(),
                public_https: BTreeMap::new(),
                streaming_https: BTreeMap::new(),
                http_terminals: Default::default(),
                workload_config: Default::default(),
                cpu_millis: 500,
                memory_bytes: 512 * 1024 * 1024,
                storage_bytes: 1024 * 1024 * 1024,
            },
        };
        let report = execute(&config, &stale).await.unwrap();
        assert_eq!(report.phase, Phase::Failed);
        assert_eq!(report.operation_id, op_new);
    }

    #[tokio::test]
    async fn invalid_vm_start_leaves_deployment_journal_and_live_workload_untouched() -> Result<()>
    {
        struct Recorder {
            requests: std::sync::Mutex<Vec<VmRequest>>,
        }
        impl VmControl for Recorder {
            fn invoke(
                &self,
                req: VmRequest,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>>
            {
                self.requests.lock().unwrap().push(req);
                Box::pin(std::future::ready(Ok(
                    b"ActiveState=active\nSubState=running\nMainPID=42\n".to_vec(),
                )))
            }
        }

        let root = tempfile::tempdir()?;
        let ca_path = root.path().join("ca.pem");
        fs::write(&ca_path, b"ca-cert")?;
        let mut config: Config = serde_json::from_value(json!({
            "state": root.path(),
            "asp_url": "https://asp.example",
            "ca_certificate": ca_path,
            "capacity": {
                "backend": "vm",
                "architecture": "x86_64",
                "cpu_millis": 1000,
                "profiles": ["actr.component/1"],
                "storage_bytes": 8192,
                "memory_bytes": 1024
            }
        }))?;
        let control = Arc::new(Recorder {
            requests: Default::default(),
        });
        config.vm_control = Some(control.clone());

        let service = Uuid::new_v4();
        let service_dir = root.path().join("services").join(service.to_string());
        fs::create_dir_all(&service_dir)?;
        let deployment_path = service_dir.join("deployment.json");
        let original_deployment = b"{\"existing\":true}";
        fs::write(&deployment_path, original_deployment)?;
        let journal = journal_path(root.path(), service);
        fs::create_dir_all(journal.parent().unwrap())?;
        let original_journal = serde_json::to_vec(&Journal {
            revision: 2,
            report: None,
        })?;
        private_write(&journal, &original_journal)?;

        for action in ["start", "restart", "stop", "delete"] {
            let task: Task = serde_json::from_value(json!({
                "operation_id": Uuid::nil(),
                "service_id": service,
                "pool_id": Uuid::new_v4(),
                "revision": 3,
                "action": action,
                "deployment": {
                    "package": {
                        "name": "svc",
                        "profile": "actr.component/1",
                        "service": {
                            "sha256": "a".repeat(64),
                            "actor_type": "example.org/s@1.0.0",
                            "public_key": "",
                            "key_id": ""
                        }
                    },
                    "realm": "fixture@example.org",
                    "issuer": "https://example.org",
                    "ice_urls": [],
                    "signaling": "wss://example.org",
                    "service_href": "https://example.org",
                    "open_join": false,
                    "profile_sequence": 1,
                    "cpu_millis": 1000,
                    "memory_bytes": 1024,
                    "storage_bytes": 4096
                }
            }))?;
            let report = execute(&config, &task).await?;
            assert_eq!(report.phase, Phase::Failed);
            assert!(vm(&config, &task).await.is_err());
        }
        for (op, svc, rev) in [
            (Uuid::new_v4(), Uuid::nil(), 3),
            (Uuid::new_v4(), service, 0),
        ] {
            for action in ["stop", "delete"] {
                let task: Task = serde_json::from_value(json!({
                    "operation_id": op,
                    "service_id": svc,
                    "pool_id": Uuid::new_v4(),
                    "revision": rev,
                    "action": action,
                    "deployment": {
                        "package": {
                            "name": "svc",
                            "profile": "actr.component/1",
                            "service": {
                                "sha256": "a".repeat(64),
                                "actor_type": "example.org/s@1.0.0",
                                "public_key": "",
                                "key_id": ""
                            }
                        },
                        "realm": "fixture@example.org",
                        "issuer": "https://example.org",
                        "ice_urls": [],
                        "signaling": "wss://example.org",
                        "service_href": "https://example.org",
                        "open_join": false,
                        "profile_sequence": 1,
                        "cpu_millis": 1000,
                        "memory_bytes": 1024,
                        "storage_bytes": 4096
                    }
                }))?;
                let report = execute(&config, &task).await?;
                assert_eq!(report.phase, Phase::Failed);
                assert!(vm(&config, &task).await.is_err());
            }
        }
        assert_eq!(fs::read(&deployment_path)?, original_deployment);
        assert_eq!(fs::read(&journal)?, original_journal);
        assert!(control.requests.lock().unwrap().is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn observe_workloads_stops_after_receiver_drop_even_when_list_fails() -> Result<()> {
        struct FailingList {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl VmControl for FailingList {
            fn invoke(
                &self,
                req: VmRequest,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + '_>>
            {
                if req == VmRequest::List {
                    self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                Box::pin(std::future::ready(Err(anyhow!("list failed"))))
            }
        }

        let root = tempfile::tempdir()?;
        let ca_path = root.path().join("ca.pem");
        fs::write(&ca_path, b"ca-cert")?;
        let mut config: Config = serde_json::from_value(json!({
            "state": root.path(),
            "asp_url": "https://asp.example",
            "ca_certificate": ca_path,
            "capacity": {
                "backend": "vm",
                "architecture": "x86_64",
                "cpu_millis": 1000,
                "profiles": ["actr.component/1"],
                "storage_bytes": 8192,
                "memory_bytes": 1024
            }
        }))?;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        config.vm_control = Some(Arc::new(FailingList {
            calls: calls.clone(),
        }));

        let (samples, receiver) = watch::channel(None);
        let observer = tokio::spawn(observe_workloads(Arc::new(config), samples));
        tokio::task::yield_now().await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        drop(receiver);
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(observer.is_finished());
        Ok(())
    }
}
