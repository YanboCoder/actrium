//! WasmHost — Wasmtime Component Model host engine.
//!
//! Drives wasm workloads packaged as Component Model components. A single
//! [`WasmHost`] compiles a component once; Hyper can then derive multiple
//! internal runtime instances from that compilation, one per logical actr.
//!
//! # Contract
//!
//! The guest component must implement the `actr:workload@0.8.0`
//! `actr-workload-guest-v2` world defined in
//! `crates/actr-framework/wit-v2/actr-workload.wit`. That contract carries one
//! `dispatch(envelope, ctx)` export for inbound RPC plus seventeen observation
//! hooks (lifecycle + signaling + transport + credential + mailbox),
//! exactly mirroring [`actr_framework::Workload`]. Transport host imports and
//! workload exports are real WIT `async func`s, which unlocks
//! wasmtime 46's Component Model Concurrency: multiple `dispatch` calls may
//! be in flight on one instance, cooperatively interleaving at each
//! host-import `.await`.
//!
//! Host imports (`call`, `tell`, `call-raw`, `discover`, `log-message`) are
//! serviced via the caller-supplied [`HostAbiFn`] bridge threaded into the
//! WASM [`Store`] under a per-invocation `ctx-token`.
//!
//! # Async model
//!
//! Same-instance concurrency is driven through `Store::run_concurrent`; the
//! Accessor-based host imports recover the per-call `HostAbiFn` by the
//! `ctx-token` threaded into the guest's `invocation-ctx`. The 0.1.0
//! synchronous world is retired — a component exporting it is rejected at
//! load with an actionable rebuild hint. See [`super::host_v2::WasmWorkloadV2`]
//! for the execution path.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Component as PathComponent, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use actr_config::WasiDataAccess;
use actr_framework::{Deliver, ReplyOutcome};
use cap_primitives::ambient_authority;
use cap_primitives::fs::{open_ambient_dir, open_dir_nofollow};
use tokio::time::Instant;
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Component, ResourceTable};
use wasmtime::{Config, Engine, OptLevel, RegallocAlgorithm};
use wasmtime_wasi::filesystem::{Descriptor, WasiFilesystemCtx, WasiFilesystemCtxView};
use wasmtime_wasi::p2::bindings::filesystem::preopens::Host as WasiPreopens;
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::config::{WasiDataGrant, WasmRuntimeLimits};
use crate::request_scope::RequestScope;
use crate::workload::{HostAbiFn, InvocationContext};

use super::host_v2::WasmWorkloadV2;
use super::runtime_limits::{
    EpochTicker, StoreResourceLimiter, acquire_compile, record_compile_failure,
    record_resource_denial,
};
use crate::wasm::error::{WasmError, WasmResult};

// ─────────────────────────────────────────────────────────────────────────────
// Engine configuration
// ─────────────────────────────────────────────────────────────────────────────

/// Build a wasmtime [`Config`] enabling the Component Model async path.
///
/// We pin `wasm_component_model_async(true)` and `concurrency_support(true)` —
/// the wasmtime 46 gates that govern the component-model async + concurrency
/// surface. When `concurrency_support` is off, `Store::run_concurrent`
/// panics; the V2 async world depends on it, so we set it explicitly to be
/// self-documenting and to guard against an upstream default flip.
/// Enabling it alongside `wasm_component_model_async(true)` is the supported
/// combination.
fn build_engine(limits: &WasmRuntimeLimits) -> WasmResult<Engine> {
    let mut config = Config::new();
    // `async_support(true)` was required before wasmtime 43; since then
    // the `async` Cargo feature alone enables async at the engine level.
    // We pair it with explicit component-model flags to be self-documenting.
    config.wasm_component_model(true);
    config.wasm_component_model_async(true);
    config.wasm_component_model_threading(false);
    config.wasm_shared_everything_threads(false);
    // Explicitly gate the concurrency surface (`run_concurrent`) on. Defaults
    // to true on wasmtime 46; pinned here so a future default flip can never
    // silently turn the V2 concurrent runner into a runtime panic.
    config.concurrency_support(true);
    // issue #346: fuel + epoch preempt non-yielding compute (a pure-compute
    // infinite loop never awaits a host import, so DispatchConcurrency's
    // dispatch_timeout cannot interrupt it — fuel/epoch insert check points
    // into the compiled wasm). Stack caps guard against stack-overflow
    // recursion. `fuel_async_yield_interval = None` traps on exhaustion; the
    // instance is rebuilt on the next entry (`WasmWorkloadV2::ensure_instance`).
    config.consume_fuel(true);
    config.epoch_interruption(true);
    config.max_wasm_stack(limits.max_wasm_stack);
    config.async_stack_size(limits.async_stack_size);
    // NOTE: `fuel_async_yield_interval` is a `Store` method in wasmtime 46
    // (not `Config`); set per-store in `instantiate_parts_v2`.
    if std::env::var_os("ACTR_WASM_FAST_COMPILE").is_some() {
        config.cranelift_opt_level(OptLevel::None);
        config.cranelift_regalloc_algorithm(RegallocAlgorithm::SinglePass);
    }
    Engine::new(&config)
        .map_err(|e| WasmError::LoadFailed(format!("wasmtime engine construction failed: {e}")))
}

// ─────────────────────────────────────────────────────────────────────────────
// HostState — per-Store runtime state
// ─────────────────────────────────────────────────────────────────────────────

/// Per-instance host state threaded through the wasmtime [`Store`].
///
/// Holds:
/// - the WASI p2 context + resource table (required for any component
///   that transitively imports WASI interfaces);
/// - a per-invocation table keyed by `ctx-token`, holding the
///   [`InvocationContext`] + [`HostAbiFn`] for every in-flight dispatch on
///   the 0.6.0 async world — installed before `call_dispatch` and retired
///   after, so the Accessor-based host imports recover the right per-call
///   state without a shared single slot that would cross-talk;
/// - stream callback token tracking, so a callback registered during one
///   invocation but invoked later resolves back to a live token.
/// - issue #346 per-store resource limits (memory/table/instance caps).
pub(crate) struct HostState {
    wasi: WasiCtx,
    pub(super) egress: Option<Arc<crate::egress::EgressBroker>>,
    egress_token: Option<u64>,
    isolate_wasi_runtime: bool,
    table: ResourceTable,
    /// Per-invocation table keyed by `ctx-token`, used by the V2 (0.6.0
    /// async world) Accessor-based host imports. Each in-flight invocation
    /// keys its own `HostAbiFn` / `InvocationContext` by its token, so the
    /// static Accessor import methods recover the correct one without a
    /// shared single slot that would cross-talk.
    invocations: HashMap<u64, InvocationEntry>,
    /// V2 stream callbacks are registered during one invocation but execute
    /// later, after that invocation's token has been retired. Guest callbacks
    /// commonly capture the registering `WasmContext`, so remember which token
    /// that context carries for each stream. While a DataChunk callback is
    /// active, `stream_token_aliases` temporarily resolves the captured token
    /// to the callback invocation's live token/HostAbiFn.
    stream_context_tokens: HashMap<String, u64>,
    stream_token_aliases: HashMap<u64, u64>,
    /// Monotonic token allocator. Token zero is reserved as invalid so a guest
    /// that omits its invocation context can never alias the first real call.
    /// Reset to one whenever the map is cleared on a trap-poison so a rebuilt
    /// instance starts from a clean sheet.
    next_token: u64,
    /// issue #346: per-store resource limits (memory/table/instance caps).
    /// Installed via `Store::limiter` so `memory.grow`/`table.grow` over the
    /// bound trap (or return an error, per `trap_on_grow_failure`).
    pub(crate) limits: StoreResourceLimiter,
}

/// Poll and drop a host ABI future in the runtime that accepted its invocation.
pub(super) struct CallerRuntimeFuture<F: std::future::Future + ?Sized> {
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) future: Option<std::pin::Pin<Box<F>>>,
}

impl<F: std::future::Future + ?Sized> std::future::Future for CallerRuntimeFuture<F> {
    type Output = F::Output;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let runtime = self.runtime.clone();
        let _guard = runtime.enter();
        self.future
            .as_mut()
            .expect("host future must exist until dropped")
            .as_mut()
            .poll(cx)
    }
}

impl<F: std::future::Future + ?Sized> Drop for CallerRuntimeFuture<F> {
    fn drop(&mut self) {
        let _guard = self.runtime.enter();
        drop(self.future.take());
    }
}

/// One live invocation's host-facing state, keyed by `ctx-token` in
/// [`HostState::invocations`].
pub(super) type ActiveEgress = Arc<std::sync::Mutex<Vec<Arc<OnceLock<String>>>>>;
pub(super) type EgressIds = Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>;

pub(crate) struct InvocationEntry {
    pub(crate) ctx: InvocationContext,
    pub(super) caller_runtime: Option<tokio::runtime::Handle>,
    pub(super) request_scope: Option<Arc<RequestScope>>,
    pub(super) active_egress: ActiveEgress,
    pub(super) uncertain_egress: EgressIds,
    pub(super) cancelled_egress: EgressIds,
    pub(super) pending_reply: Option<ReplyOutcome>,
    pub(crate) host_abi: HostAbiFn,
    pub(crate) reply_deliver: Option<Arc<dyn Deliver>>,
    /// Whether expiry should emit an error RESPONSE. TELL invocations still
    /// complete dedup on expiry but do not send anything over the wire.
    pub(crate) expects_response: bool,
    /// Set by the generated EXPLICIT dispatch arm before handing a movable
    /// reply handle to user code. Unclaimed return bytes, including empty
    /// protobuf payloads, still follow the dispatch-return contract.
    pub(crate) reply_claimed: Option<Arc<AtomicBool>>,
    /// Caller deadline for an explicitly claimed reply. An unbounded reply
    /// falls back to the in-flight TTL.
    pub(crate) reply_deadline: Option<Instant>,
    /// Admission time on the runtime's monotonic clock. Deferred reply tokens
    /// are retired after the same TTL as the pump's outstanding-reply entry.
    pub(crate) admitted_at: Instant,
    /// The guest dispatch export has returned. A claimed deferred reply keeps
    /// the entry alive until the reply import wins or the caller deadline
    /// expires.
    pub(crate) dispatch_finished: bool,
    /// The guest has accepted responsibility for the response by calling the
    /// EXPLICIT reply import. Keep the entry available until dispatch also
    /// finishes so the handler can continue using its context after replying.
    pub(crate) reply_completed: bool,
}

impl std::fmt::Debug for HostState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostState")
            .field("invocations", &self.invocations.len())
            .field("stream_context_tokens", &self.stream_context_tokens.len())
            .field("stream_token_aliases", &self.stream_token_aliases.len())
            .field("next_token", &self.next_token)
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
fn directory_identity(file: &File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(target_os = "macos")]
fn macos_filesystem_root(directory: &File) -> std::io::Result<bool> {
    use std::ffi::{CStr, OsStr};
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    fn mount_info(file: &File) -> std::io::Result<libc::statfs> {
        let mut info = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the descriptor is live and the output buffer has the expected layout.
        if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a successful fstatfs call initializes the buffer.
        Ok(unsafe { info.assume_init() })
    }

    let info = mount_info(directory)?;
    // SAFETY: f_mntonname is a NUL-terminated kernel-provided path.
    let mount_path = unsafe { CStr::from_ptr(info.f_mntonname.as_ptr()) };
    let mount_path = Path::new(OsStr::from_bytes(mount_path.to_bytes()));
    let root = open_ambient_dir(mount_path, ambient_authority())?;
    let root_info = mount_info(&root)?;
    // SAFETY: both filesystem IDs are initialized values of the same C type.
    let same_filesystem = unsafe {
        libc::memcmp(
            std::ptr::addr_of!(info.f_fsid).cast(),
            std::ptr::addr_of!(root_info.f_fsid).cast(),
            std::mem::size_of::<libc::fsid_t>(),
        ) == 0
    };
    if !same_filesystem {
        return Err(std::io::Error::other(
            "WASI data volume changed during validation",
        ));
    }
    Ok(directory_identity(directory)? == directory_identity(&root)?)
}

#[cfg(target_os = "linux")]
fn linux_filesystem_root(parent: &File, directory: &File) -> Option<bool> {
    use std::os::fd::AsRawFd;

    fn mount_id(file: &File) -> Option<u64> {
        std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))?
            .trim()
            .parse()
            .ok()
    }

    let mount_id_for_dir = mount_id(directory)?;
    if mount_id_for_dir == mount_id(parent)? {
        return Some(false);
    }

    // Match the opened mount by ID so a bind mount of a subdirectory
    // remains usable, even if it crosses a device boundary.
    let mounts = std::fs::read("/proc/self/mountinfo").ok()?;
    linux_mount_is_filesystem_root(&mounts, mount_id_for_dir)
}

#[cfg(target_os = "linux")]
fn require_linux_mount_check(result: Option<bool>, directory: &Path) -> WasmResult<bool> {
    result.ok_or_else(|| {
        WasmError::LoadFailed(format!(
            "cannot verify whether WASI data directory `{}` is a filesystem root; Linux mount metadata is unavailable",
            directory.display()
        ))
    })
}

#[cfg(target_os = "linux")]
fn linux_mount_is_filesystem_root(mounts: &[u8], mount_id: u64) -> Option<bool> {
    let id = mount_id.to_string();
    for line in mounts.split(|byte| *byte == b'\n') {
        let mut fields = line.split(|byte| *byte == b' ');
        if fields.next() == Some(id.as_bytes()) {
            return Some(fields.nth(2)? == b"/");
        }
    }
    None
}

#[cfg(windows)]
fn directory_identity(file: &File) -> std::io::Result<(u64, [u8; 16])> {
    use std::mem::{MaybeUninit, size_of};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };

    let mut info = MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: file owns the handle and the buffer matches the requested information class.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a successful call initializes the complete FILE_ID_INFO.
    let info = unsafe { info.assume_init() };
    if info.FileId.Identifier == [0; 16] {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "filesystem returned no directory identifier",
        ));
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

impl HostState {
    pub(crate) fn new(limits: &WasmRuntimeLimits) -> Self {
        Self {
            wasi: WasiCtxBuilder::new().inherit_stdio().build(),
            egress: None,
            egress_token: None,
            isolate_wasi_runtime: false,
            table: ResourceTable::new(),
            invocations: HashMap::new(),
            stream_context_tokens: HashMap::new(),
            stream_token_aliases: HashMap::new(),
            next_token: 1,
            limits: StoreResourceLimiter::new(limits),
        }
    }

    pub(super) fn install_egress(&mut self, egress: Option<Arc<crate::egress::EgressBroker>>) {
        if egress.is_some() {
            self.wasi = WasiCtxBuilder::new()
                .allow_tcp(false)
                .allow_udp(false)
                .allow_ip_name_lookup(false)
                .build();
        }
        self.egress = egress;
    }

    pub(super) fn set_egress_token(&mut self, token: Option<u64>) {
        self.egress_token = token;
    }

    pub(super) fn egress_invocation(
        &self,
        token: u64,
    ) -> Option<(&Arc<crate::egress::EgressBroker>, &InvocationEntry)> {
        if self.egress_token != Some(token) {
            return None;
        }
        let entry = self.invocations.get(&token)?;
        if entry.reply_completed {
            return None;
        }
        Some((self.egress.as_ref()?, entry))
    }

    pub(super) fn set_wasi_runtime_isolation(&mut self, enabled: bool) {
        self.isolate_wasi_runtime = enabled;
    }

    pub(super) fn preopen_data_dir(
        directory: &Path,
        access: WasiDataAccess,
    ) -> WasmResult<WasiFilesystemCtx> {
        if !directory.is_absolute() {
            return Err(WasmError::LoadFailed(
                "WASI data directory must be an absolute path".into(),
            ));
        }
        let directory = directory.canonicalize().map_err(|error| {
            WasmError::LoadFailed(format!(
                "cannot resolve WASI data directory `{}`: {error}",
                directory.display()
            ))
        })?;
        let expected = Self::open_expected_data_dir(&directory)?;
        Self::validated_data_preopen(&directory, &expected, access)
    }

    fn open_expected_data_dir(directory: &Path) -> WasmResult<File> {
        let root = directory
            .ancestors()
            .last()
            .expect("a path is its own ancestor");
        if directory == root {
            return Err(WasmError::LoadFailed(
                "WASI data directory cannot be a filesystem root".into(),
            ));
        }
        let relative = directory.strip_prefix(root).expect("root is a path prefix");
        let mut components = relative.components();
        let invalid_path =
            || WasmError::LoadFailed("WASI data directory must have a canonical path".into());
        let Some(PathComponent::Normal(name)) = components.next_back() else {
            return Err(invalid_path());
        };
        let open_error = |error| {
            WasmError::LoadFailed(format!(
                "cannot open WASI data directory `{}`: {error}",
                directory.display()
            ))
        };
        // Walk from the root by handle so a replaced component cannot redirect the expected open.
        let root = open_ambient_dir(root, ambient_authority()).map_err(open_error)?;
        let mut parent = root.try_clone().map_err(open_error)?;
        for component in components {
            let PathComponent::Normal(ancestor) = component else {
                return Err(invalid_path());
            };
            parent = open_dir_nofollow(&parent, Path::new(ancestor)).map_err(open_error)?;
        }
        let opened = open_dir_nofollow(&parent, Path::new(name)).map_err(open_error)?;
        let identity = directory_identity(&opened).map_err(open_error)?;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let mounted_root = identity.0 != directory_identity(&parent).map_err(open_error)?.0;
        #[cfg(target_os = "linux")]
        let mounted_root =
            require_linux_mount_check(linux_filesystem_root(&parent, &opened), directory)?;
        #[cfg(target_os = "macos")]
        let mounted_root = macos_filesystem_root(&opened).map_err(open_error)?;
        if mounted_root || identity == directory_identity(&root).map_err(open_error)? {
            return Err(WasmError::LoadFailed(
                "WASI data directory cannot be a filesystem root".into(),
            ));
        }
        Ok(opened)
    }

    fn validated_data_preopen(
        directory: &Path,
        expected: &File,
        access: WasiDataAccess,
    ) -> WasmResult<WasiFilesystemCtx> {
        let perms = match access {
            WasiDataAccess::ReadOnly => FsPerms::ReadOnly,
            WasiDataAccess::ReadWrite => FsPerms::ReadWrite,
        };
        let mut wasi = WasiCtxBuilder::new();
        wasi.preopened_dir(directory, "/data", perms)
            .map_err(|error| {
                WasmError::LoadFailed(format!(
                    "cannot preopen WASI data directory `{}`: {error}",
                    directory.display()
                ))
            })?;
        let mut wasi = wasi.build();
        let filesystem = wasi.filesystem();
        let mut table = ResourceTable::new();
        // P2 exposes the descriptor backed by Wasmtime's already opened directory.
        let preopens = WasiPreopens::get_directories(&mut WasiFilesystemCtxView {
            ctx: filesystem,
            table: &mut table,
        })
        .map_err(|error| WasmError::LoadFailed(format!("cannot inspect WASI preopen: {error}")))?;
        let [(resource, _)] = preopens.as_slice() else {
            return Err(WasmError::LoadFailed(
                "expected exactly one WASI data preopen".into(),
            ));
        };
        let Descriptor::Dir(opened) = table.get(resource).map_err(|error| {
            WasmError::LoadFailed(format!("cannot read WASI descriptor: {error}"))
        })?
        else {
            return Err(WasmError::LoadFailed(
                "WASI data preopen is not a directory".into(),
            ));
        };
        let identify_error = |error| {
            WasmError::LoadFailed(format!(
                "cannot identify opened WASI data directory: {error}"
            ))
        };
        if directory_identity(&opened.dir).map_err(identify_error)?
            != directory_identity(expected).map_err(identify_error)?
        {
            return Err(WasmError::LoadFailed(format!(
                "WASI data directory `{}` changed before preopen",
                directory.display()
            )));
        }
        Ok(std::mem::take(filesystem))
    }

    pub(super) fn set_wasi_filesystem(
        &mut self,
        filesystem: wasmtime_wasi::filesystem::WasiFilesystemCtx,
    ) {
        *self.wasi.filesystem() = filesystem;
    }

    /// Allocate a fresh `ctx-token` and register a live invocation's
    /// `InvocationContext` + `HostAbiFn` under it. Returns the token to
    /// thread into the guest's `invocation-ctx` (V2 world). Tokens are
    /// monotonic within a Store's lifetime.
    pub(crate) fn alloc_invocation(&mut self, ctx: InvocationContext, host_abi: HostAbiFn) -> u64 {
        self.alloc_invocation_with_reply(ctx, host_abi, None, false, None, None, None)
    }

    /// Allocate an invocation and retain the host-side reply sink used by the
    /// synchronous Rust guest `Reply<T>` bridge. Non-dispatch lifecycle and
    /// observation entries do not need a reply sink and use
    /// [`Self::alloc_invocation`] above.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn alloc_invocation_with_reply(
        &mut self,
        ctx: InvocationContext,
        host_abi: HostAbiFn,
        reply_deliver: Option<Arc<dyn Deliver>>,
        expects_response: bool,
        reply_claimed: Option<Arc<AtomicBool>>,
        reply_deadline: Option<Instant>,
        request_scope: Option<Arc<RequestScope>>,
    ) -> u64 {
        self.sweep_expired_deferred_replies(crate::lifecycle::dedup::INFLIGHT_TTL, Instant::now());
        // The guest runtime isolates filesystem work; host operations belong to
        // the runtime that accepted the invocation and its deadline.
        let caller_runtime = self
            .isolate_wasi_runtime
            .then(tokio::runtime::Handle::try_current)
            .and_then(Result::ok);
        let host_abi = if let Some(runtime) = caller_runtime.clone() {
            let inner = host_abi;
            Arc::new(
                move |op| -> std::pin::Pin<
                    Box<
                        dyn std::future::Future<Output = crate::workload::HostOperationResult>
                            + Send,
                    >,
                > {
                    let runtime = runtime.clone();
                    let future = {
                        let _guard = runtime.enter();
                        inner(op)
                    };
                    Box::pin(CallerRuntimeFuture {
                        runtime,
                        future: Some(future),
                    })
                },
            ) as HostAbiFn
        } else {
            host_abi
        };
        let token = if self.egress.is_some() {
            loop {
                let candidate = uuid::Uuid::new_v4().as_u64_pair().1;
                if !self.invocations.contains_key(&candidate) {
                    break candidate;
                }
            }
        } else {
            let token = self.next_token;
            self.next_token = self.next_token.wrapping_add(1).max(1);
            token
        };
        let reply_claimed = reply_claimed.or_else(|| {
            reply_deliver
                .as_ref()
                .map(|_| Arc::new(AtomicBool::new(false)))
        });
        self.invocations.insert(
            token,
            InvocationEntry {
                ctx,
                caller_runtime,
                request_scope,
                active_egress: Arc::default(),
                uncertain_egress: Arc::default(),
                cancelled_egress: Arc::default(),
                pending_reply: None,
                host_abi,
                reply_deliver,
                expects_response,
                reply_claimed,
                reply_deadline,
                admitted_at: Instant::now(),
                dispatch_finished: false,
                reply_completed: false,
            },
        );
        token
    }

    /// Clone the `HostAbiFn` registered for `token`, if any. `HostAbiFn` is
    /// an `Arc`, so the clone is a refcount bump safe to carry across an
    /// `.await` inside an Accessor host method (the store borrow is not
    /// held across the await).
    pub(crate) fn invocation_host_abi(&self, token: u64) -> Option<HostAbiFn> {
        let token = self
            .stream_token_aliases
            .get(&token)
            .copied()
            .unwrap_or(token);
        let bridge = self.invocations.get(&token)?.host_abi.clone();
        if self.egress.is_none() {
            return Some(bridge);
        }
        Some(Arc::new(move |operation| {
            use crate::workload::{HostOperation, HostOperationResult};
            // TODO(#486): Require a scoped grant for DataStream registration and sends.
            if matches!(
                operation,
                HostOperation::Call(_)
                    | HostOperation::CallRaw(_)
                    | HostOperation::ScopedActrCall { .. }
                    | HostOperation::Tell(_)
                    | HostOperation::Discover(_)
            ) {
                Box::pin(async {
                    HostOperationResult::Error(actr_protocol::ActrError::PermissionDenied(
                        "this Service must use scoped egress".into(),
                    ))
                })
            } else {
                bridge(operation)
            }
        }))
    }

    pub(crate) fn invocation_exists(&self, token: u64) -> bool {
        self.invocations.contains_key(&token)
    }

    pub(crate) fn invocation_reply_enabled(&self, token: u64) -> bool {
        let token = self.effective_invocation_token(token);
        self.invocations
            .get(&token)
            .is_some_and(|entry| entry.reply_deliver.is_some())
    }

    pub(crate) fn invocation_reply_completed(&self, token: u64) -> bool {
        let token = self.effective_invocation_token(token);
        self.invocations
            .get(&token)
            .is_some_and(|entry| entry.reply_completed)
    }

    pub(crate) fn invocation_reply_claimed(&self, token: u64) -> bool {
        let token = self.effective_invocation_token(token);
        self.invocations
            .get(&token)
            .and_then(|entry| entry.reply_claimed.as_ref())
            .is_some_and(|claimed| claimed.load(Ordering::Acquire))
    }

    pub(crate) fn unclaimed_reply_deliver(&self, token: u64) -> Option<Arc<dyn Deliver>> {
        let token = self.effective_invocation_token(token);
        let entry = self.invocations.get(&token)?;
        (!entry.reply_completed && !self.invocation_reply_claimed(token))
            .then(|| entry.reply_deliver.clone())
            .flatten()
    }

    pub(crate) fn claim_invocation_reply(&self, token: u64) -> bool {
        let token = self.effective_invocation_token(token);
        self.invocations
            .get(&token)
            .and_then(|entry| entry.reply_claimed.as_ref())
            .map(|claimed| {
                claimed.store(true, Ordering::Release);
                true
            })
            .unwrap_or(false)
    }

    /// Associate a successfully registered stream with the token embedded in
    /// the guest callback's captured `WasmContext`.
    pub(crate) fn register_stream_context(&mut self, stream_id: String, token: u64) {
        self.stream_context_tokens.insert(stream_id, token);
    }

    /// Forget the captured context associated with an unregistered stream.
    pub(crate) fn unregister_stream_context(&mut self, stream_id: &str) {
        self.stream_context_tokens.remove(stream_id);
    }

    /// Temporarily route a registered callback's captured token through the
    /// currently-active DataChunk invocation. DataChunk commands are runner
    /// barriers, so at most one alias for a stream callback is active.
    pub(crate) fn begin_stream_callback(
        &mut self,
        stream_id: &str,
        invocation_token: u64,
    ) -> Option<u64> {
        let captured_token = self.stream_context_tokens.get(stream_id).copied()?;
        if captured_token != invocation_token {
            self.stream_token_aliases
                .insert(captured_token, invocation_token);
        }
        Some(captured_token)
    }

    /// Remove the temporary alias installed by [`Self::begin_stream_callback`].
    pub(crate) fn end_stream_callback(
        &mut self,
        captured_token: Option<u64>,
        invocation_token: u64,
    ) {
        let Some(captured_token) = captured_token else {
            return;
        };
        if captured_token != invocation_token
            && self.stream_token_aliases.get(&captured_token) == Some(&invocation_token)
        {
            self.stream_token_aliases.remove(&captured_token);
        }
    }

    /// Retire the invocation registered for `token` once its guest call has
    /// completed (success or business error). No-op if already gone.
    pub(crate) fn remove_invocation(&mut self, token: u64) {
        if self.egress_token == Some(token) {
            self.egress_token = None;
        }
        self.invocations.remove(&token);
    }

    fn effective_invocation_token(&self, token: u64) -> u64 {
        self.stream_token_aliases
            .get(&token)
            .copied()
            .unwrap_or(token)
    }

    /// Mark the guest dispatch export complete. Retain the invocation only for
    /// a successful EXPLICIT dispatch whose claimed reply is still pending.
    pub(crate) fn finish_invocation(&mut self, token: u64, retain_for_reply: bool) {
        let token = self.effective_invocation_token(token);
        if self.egress_token == Some(token) {
            self.egress_token = None;
        }
        let should_remove = match self.invocations.get_mut(&token) {
            Some(entry) => {
                entry.dispatch_finished = true;
                !retain_for_reply || entry.reply_completed
            }
            None => false,
        };
        if should_remove {
            self.invocations.remove(&token);
        }
    }

    /// Record an accepted EXPLICIT reply. The token remains live while the
    /// guest dispatch export is still running, then is retired at completion.
    pub(crate) fn complete_reply(&mut self, token: u64) {
        let should_remove = match self.invocations.get_mut(&token) {
            Some(entry) => {
                entry.reply_completed = true;
                entry.dispatch_finished
            }
            None => false,
        };
        if should_remove {
            self.invocations.remove(&token);
        }
    }

    /// Deliver a reply from the synchronous Rust guest bridge. The guest
    /// supplies the encoded result, while the host-side sink owns transport,
    /// deduplication, and first-write-wins semantics.
    pub(crate) fn deliver_reply(
        &mut self,
        token: u64,
        result: Result<bytes::Bytes, actr_protocol::ActrError>,
    ) -> bool {
        // A deferred Reply owns the RPC that created it, even while stream
        // operations resolve through the active callback's context.
        let result = result.map_err(|error| self.sanitize_guest_error(token, error));
        if self.egress.is_some()
            && let Some(entry) = self.invocations.get_mut(&token)
            && !entry.dispatch_finished
            && entry.reply_deliver.is_some()
        {
            if entry.reply_completed {
                return true;
            }
            entry.pending_reply = Some(ReplyOutcome {
                request_id: entry.ctx.request_id.clone(),
                result,
                emit_response: entry.expects_response,
            });
            entry.reply_completed = true;
            return true;
        }
        let Some((deliver, request_id, expects_response, caller_runtime)) =
            self.invocations.get(&token).and_then(|entry| {
                entry.reply_deliver.clone().map(|deliver| {
                    (
                        deliver,
                        entry.ctx.request_id.clone(),
                        entry.expects_response,
                        entry.caller_runtime.clone(),
                    )
                })
            })
        else {
            return false;
        };
        let _guard = caller_runtime.as_ref().map(tokio::runtime::Handle::enter);
        deliver.deliver(ReplyOutcome {
            request_id,
            result,
            emit_response: expects_response,
        });
        self.complete_reply(token);
        true
    }

    pub(super) fn sanitize_guest_error(
        &self,
        token: u64,
        error: actr_protocol::ActrError,
    ) -> actr_protocol::ActrError {
        if self.egress.is_none() {
            return error;
        }
        if let actr_protocol::ActrError::DeliveryUncertain { operation_id, .. } = &error
            && self.invocations.get(&token).is_some_and(|entry| {
                entry
                    .uncertain_egress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(operation_id)
            })
        {
            return actr_protocol::ActrError::DeliveryUncertain {
                operation_id: operation_id.clone(),
                cause: "scoped egress delivery is uncertain".into(),
            };
        }
        actr_protocol::ActrError::Internal("scoped guest returned an error".into())
    }

    pub(crate) fn invocation_count(&self) -> usize {
        self.invocations.len()
    }

    pub(super) fn invocation_active_egress(&self, token: u64) -> Option<ActiveEgress> {
        self.invocations
            .get(&token)
            .map(|entry| entry.active_egress.clone())
    }

    pub(super) fn invocation_uncertain_egress(&self, token: u64) -> Option<EgressIds> {
        self.invocations
            .get(&token)
            .map(|entry| entry.uncertain_egress.clone())
    }

    pub(super) fn invocation_cancelled_egress(&self, token: u64) -> Option<EgressIds> {
        self.invocations
            .get(&token)
            .map(|entry| entry.cancelled_egress.clone())
    }

    pub(super) fn flush_pending_reply(&mut self, token: u64) {
        if let Some(entry) = self.invocations.get_mut(&token)
            && let Some(outcome) = entry.pending_reply.take()
            && let Some(deliver) = &entry.reply_deliver
        {
            let _guard = entry
                .caller_runtime
                .as_ref()
                .map(tokio::runtime::Handle::enter);
            deliver.deliver(outcome);
        }
    }

    pub(super) fn has_scoped_dispatch(&self) -> bool {
        self.invocations
            .values()
            .any(|entry| entry.request_scope.is_some() && !entry.dispatch_finished)
    }

    /// Expire deferred replies whose pump-side outstanding reply has reached
    /// the RFC-0323 in-flight TTL, then retire their invocation tokens. The
    /// shared reply sink's first-write-wins gate makes this safe against a
    /// concurrent pump sweep or late guest reply.
    pub(crate) fn sweep_expired_deferred_replies(&mut self, ttl: Duration, now: Instant) -> usize {
        let before = self.invocations.len();
        self.invocations.retain(|_, entry| {
            let deferred =
                entry.dispatch_finished && !entry.reply_completed && entry.reply_deliver.is_some();
            let claimed = entry
                .reply_claimed
                .as_ref()
                .is_some_and(|claimed| claimed.load(Ordering::Acquire));
            let expires_at = entry.reply_deadline.unwrap_or(entry.admitted_at + ttl);
            let expired = deferred && claimed && now >= expires_at;
            if expired {
                let expects_response = entry.expects_response;
                let result = if expects_response {
                    Err(actr_protocol::ActrError::TimedOut)
                } else {
                    Ok(actr_framework::Bytes::new())
                };
                let _guard = entry
                    .caller_runtime
                    .as_ref()
                    .map(tokio::runtime::Handle::enter);
                entry
                    .reply_deliver
                    .as_ref()
                    .expect("deferred invocation has a reply sink")
                    .deliver_timeout(ReplyOutcome {
                        request_id: entry.ctx.request_id.clone(),
                        result,
                        emit_response: expects_response,
                    });
            }
            !expired
        });
        before - self.invocations.len()
    }

    /// Drop every live invocation and reset the token counter. Called when a
    /// trap poisons the store: the whole in-flight set is dead, so the
    /// rebuilt instance starts clean.
    pub(crate) fn clear_invocations(&mut self) {
        self.egress_token = None;
        self.invocations.clear();
        self.stream_context_tokens.clear();
        self.stream_token_aliases.clear();
        self.next_token = 1;
    }
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WasmHost
// ─────────────────────────────────────────────────────────────────────────────

/// Compiled wasm Component engine.
///
/// One `WasmHost` corresponds to one compiled component. Hyper uses it
/// internally to instantiate one runtime workload per actr instance.
pub struct WasmHost {
    engine: Engine,
    component: Component,
    limits: WasmRuntimeLimits,
    epoch_ticker: Arc<EpochTicker>,
    /// Whether this component imports the v0.6 host interface used by the
    /// explicit reply boundary. Components that do not import it (notably the
    /// C and Go V2 examples) retain the dispatch-return reply contract.
    uses_explicit_reply_boundary: bool,
}

impl std::fmt::Debug for WasmHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmHost").finish_non_exhaustive()
    }
}

impl WasmHost {
    /// Compile a Component from raw bytes.
    ///
    /// CPU-intensive; callers should run this on a blocking task.
    /// Errors include non-Component inputs (e.g. a legacy core wasm
    /// module saved in a pre-Phase-1 `.actr` package) — callers get a
    /// clear `LoadFailed` in that case and should surface the migration
    /// guidance up to the `.actr` loader.
    ///
    /// A second class of legacy input is a package built by an old SDK
    /// (wit-bindgen <= 0.57 with the async-lift ABI). wasmtime rejects
    /// the `async` canonical option on a synchronous WIT function type, so
    /// those binaries fail here; we map that to an actionable rebuild hint.
    pub fn compile(wasm_bytes: &[u8]) -> WasmResult<Self> {
        Self::compile_with_limits(wasm_bytes, &WasmRuntimeLimits::default())
    }

    /// Compile with explicit resource limits (issue #346). Production callers
    /// thread the configured [`WasmRuntimeLimits`]; tests use [`compile`].
    pub fn compile_with_limits(wasm_bytes: &[u8], limits: &WasmRuntimeLimits) -> WasmResult<Self> {
        limits.validate().map_err(WasmError::VerificationFailed)?;
        if wasm_bytes.len() > limits.max_component_bytes {
            record_resource_denial();
            return Err(WasmError::ResourceLimitExceeded("component byte size"));
        }
        let _compile_permit = acquire_compile(limits)?;
        let engine = build_engine(limits)?;
        let epoch_ticker = EpochTicker::spawn(&engine, limits.epoch_tick)?;
        let component = Component::from_binary(&engine, wasm_bytes).map_err(|e| {
            record_compile_failure();
            let raw = format!("{e:#}");
            if raw.contains("`async` canonical option requires an async function type") {
                return WasmError::LoadFailed(format!(
                    "this .actr package was built by an old SDK (wit-bindgen \
                     <= 0.57 async-lift ABI), which wasmtime rejects per \
                     the Component Model spec. Rebuild it with the current SDK, \
                     which emits the supported actr:workload@0.8.0 async-world \
                     ABI. wasmtime reported: {raw}"
                ));
            }
            WasmError::LoadFailed(format!(
                "wasm bytes did not load as a Component (this host \
                 requires Component Model binaries as of .actr format \
                 bump; wasmtime reported: {raw})"
            ))
        })?;
        // A component can import the host interface for ordinary calls,
        // logging, or discovery without importing either reply operation.
        // Looking only at the interface name therefore misclassified ordinary
        // RETURN guests as EXPLICIT and swallowed their dispatch bytes. Inspect
        // the imported interface members instead: componentization omits host
        // functions the guest does not actually use.
        let uses_explicit_reply_boundary =
            component
                .component_type()
                .imports(&engine)
                .any(|(name, import)| {
                    name == "actr:workload/host@0.8.0"
                        && matches!(
                            &import.ty,
                            ComponentItem::ComponentInstance(interface)
                                if interface.get_export(&engine, "reply").is_some()
                                    || interface.get_export(&engine, "reply-sync").is_some()
                        )
                });
        tracing::info!(wasm_bytes = wasm_bytes.len(), "wasm Component compiled");
        Ok(Self {
            engine,
            component,
            limits: *limits,
            epoch_ticker,
            uses_explicit_reply_boundary,
        })
    }

    /// Instantiate the component into a runnable internal workload.
    ///
    /// Probes the component's exported world and rejects anything that is not
    /// the sole supported `actr:workload@0.8.0` async world, then instantiates
    /// it on the `run_concurrent` async path via [`WasmWorkloadV2::instantiate`].
    /// Retired `@0.1.0` through `@0.5.0` packages (or an unrecognised world)
    /// are rejected with an actionable rebuild hint rather than loaded.
    ///
    /// Builds a fresh [`Linker`] per instance (cheap) inside the V2
    /// instantiation helper, registers WASI p2 as well as the generated
    /// `actr:workload/host@0.6.0` linker, and runs `Component::instantiate_async`.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) async fn instantiate(
        &self,
        wasi_data: Option<WasiDataGrant<'_>>,
    ) -> WasmResult<WasmWorkloadV2> {
        self.instantiate_scoped(wasi_data, None).await
    }

    pub(crate) async fn instantiate_scoped(
        &self,
        wasi_data: Option<WasiDataGrant<'_>>,
        egress: Option<Arc<crate::egress::EgressBroker>>,
    ) -> WasmResult<WasmWorkloadV2> {
        probe_world(&self.component, &self.engine)?;
        WasmWorkloadV2::instantiate(
            &self.engine,
            &self.component,
            &self.limits,
            Arc::clone(&self.epoch_ticker),
            self.uses_explicit_reply_boundary,
            wasi_data,
            egress,
        )
        .await
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// World probing
// ─────────────────────────────────────────────────────────────────────────────

/// Reject a compiled [`Component`] unless it implements the sole supported
/// `actr:workload@0.8.0` async world. The decision is grounded purely in the
/// component's exported instance types — never reads the `.actr` manifest —
/// so it reflects what the binary actually exports.
///
/// A component exporting a retired world (`@0.1.0` synchronous, the
/// `@0.2.0`/`@0.3.0` async worlds, the pre-state-hook `@0.4.0`, or the
/// pre-EXPLICIT-reply `@0.5.0`) — or no recognised world at all — is rejected
/// with an actionable rebuild hint. Older packages must be rebuilt with the
/// current SDK, which emits only the 0.8.0 async-world ABI.
fn probe_world(component: &Component, engine: &Engine) -> WasmResult<()> {
    let mut saw_v08 = false;
    let mut saw_v07 = false;
    let mut saw_v06 = false;
    let mut saw_v5 = false;
    let mut saw_v4 = false;
    let mut saw_v3 = false;
    let mut saw_v2 = false;
    let mut saw_v1 = false;
    for (name, _item) in component.component_type().exports(engine) {
        if name == "actr:workload/workload@0.8.0" {
            saw_v08 = true;
        } else if name.starts_with("actr:workload/workload@0.7.0") {
            saw_v07 = true;
        } else if name.starts_with("actr:workload/workload@0.6.0") {
            saw_v06 = true;
        } else if name.starts_with("actr:workload/workload@0.5.0") {
            saw_v5 = true;
        } else if name.starts_with("actr:workload/workload@0.4.0") {
            saw_v4 = true;
        } else if name.starts_with("actr:workload/workload@0.3.0") {
            saw_v3 = true;
        } else if name.starts_with("actr:workload/workload@0.2.0") {
            saw_v2 = true;
        } else if name.starts_with("actr:workload/workload@0.1.0") {
            saw_v1 = true;
        }
    }
    let recognized_worlds = u8::from(saw_v1)
        + u8::from(saw_v2)
        + u8::from(saw_v3)
        + u8::from(saw_v4)
        + u8::from(saw_v5)
        + u8::from(saw_v06)
        + u8::from(saw_v07)
        + u8::from(saw_v08);
    if saw_v08 && recognized_worlds == 1 {
        return Ok(());
    }
    if recognized_worlds > 1 {
        return Err(WasmError::LoadFailed(
            "component exports multiple actr:workload/workload ABI versions; \
             a package must implement exactly one world (rebuild with the current \
             SDK, which emits only @0.8.0)"
                .to_string(),
        ));
    }
    if saw_v07 {
        return Err(WasmError::LoadFailed(
            "component exports the retired actr:workload@0.7.0 world with the old Actr identity record; rebuild the package with the current SDK, which emits actr:workload@0.8.0".to_string(),
        ));
    }
    if saw_v5 {
        return Err(WasmError::LoadFailed(
            "component exports the retired actr:workload@0.5.0 async world, whose \
             invocation context and host imports predate the EXPLICIT reply \
             boundary; rebuild the package with the current SDK, which emits \
             actr:workload@0.8.0"
                .to_string(),
        ));
    }
    if saw_v06 {
        return Err(WasmError::LoadFailed(
            "component exports the retired actr:workload@0.6.0 async world; rebuild the \
             package with the current SDK, which emits actr:workload@0.8.0"
                .to_string(),
        ));
    }
    if saw_v4 {
        return Err(WasmError::LoadFailed(
            "component exports the retired actr:workload@0.4.0 async world, which \
             predates the required on-webrtc-state-changed guest export; rebuild \
             the package with the current SDK, which emits actr:workload@0.8.0"
                .to_string(),
        ));
    }
    if saw_v3 {
        return Err(WasmError::LoadFailed(
            "component exports the retired actr:workload@0.3.0 async world, whose \
             host call imports do not carry the declared payload-type lane; \
             rebuild the package with the current SDK, which emits \
             actr:workload@0.8.0"
                .to_string(),
        ));
    }
    if saw_v2 {
        return Err(WasmError::LoadFailed(
            "component exports the retired actr:workload@0.2.0 async world, whose \
             host call imports do not carry a caller-selected timeout; rebuild the \
             package with the current SDK, which emits actr:workload@0.8.0"
                .to_string(),
        ));
    }
    if saw_v1 {
        return Err(WasmError::LoadFailed(
            "component exports the retired actr:workload@0.1.0 synchronous world; \
             rebuild the package with the current SDK, which emits only the \
             actr:workload@0.8.0 async-world ABI"
                .to_string(),
        ));
    }
    Err(WasmError::LoadFailed(
        "component exports no recognised actr:workload/workload world \
         (expected @0.8.0); rebuild the package with a current SDK"
            .to_string(),
    ))
}

/// Convert the invocation timeout into an epoch deadline (tick count).
/// Rounded up so the deadline is never shorter than the timeout. The epoch
/// interrupt is a backstop for fuel: it fires even if a tight loop burns no
/// fuel in a single Wasm op, provided a background ticker is advancing the
/// engine epoch (`Store::set_epoch_deadline` is relative to the engine epoch
/// at call time).
pub(crate) fn epoch_deadline_ticks(limits: &WasmRuntimeLimits) -> u64 {
    let tick_nanos = limits.epoch_tick.as_nanos().max(1);
    u64::try_from(limits.invocation_timeout.as_nanos() / tick_nanos)
        .unwrap_or(u64::MAX)
        .saturating_add(1)
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
