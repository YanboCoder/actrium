# Actr Kotlin API Reference

This document provides a comprehensive reference for both the low-level (UniFFI-generated) and high-level (DSL) APIs.

## Package Structure

| Package | Purpose |
|---------|---------|
| `io.actrium.actr` | UniFFI-generated raw bindings (import for low-level access) |
| `io.actrium.actr.dsl` | High-level Kotlin-idiomatic API (recommended for app developers) |

For most use cases, `import io.actrium.actr.dsl.*` gives you everything you need.

---

## High-Level API (DSL Layer)

### ActrNode

High-level wrapper around the generated `ActrNode`. Retains `DynamicWorkload`
references, and monitored factories retain Android network resources to prevent
premature garbage collection.

**Companion factories:**

| Method | Description |
|--------|-------------|
| `suspend fun fromPackageFile(configPath: String, packagePath: String, observers: RuntimeObservers? = null): ActrNode` | Create from TOML config + `.actr` package file paths; pass `observers` to observe transport readiness |
| `suspend fun fromPackageFileWithMonitoring(configPath, packagePath, context, scope, onNetworkStatusLog, observers: RuntimeObservers? = null): ActrNode` | Create a package-backed node with retained `NetworkEventHandle` + started `NetworkMonitor`; pass `observers` for transport readiness |
| `suspend fun fromPackageFile(configURL: URL, packageURL: URL, observers: RuntimeObservers? = null): ActrNode` | URL-based overload — validates file URLs; passes `observers` through |
| `suspend fun fromPackageFileWithMonitoring(configURL, packageURL, context, scope, onNetworkStatusLog, observers: RuntimeObservers? = null): ActrNode` | URL-based monitored package-backed overload; passes `observers` through |
| `suspend fun linked(configPath: String, actrType: ActrType, workload: DynamicWorkload): ActrNode` | Create a linked node with a Kotlin workload |
| `suspend fun linkedWithMonitoring(configPath, actrType, workload, context, scope, onNetworkStatusLog): ActrNode` | Create a linked node with retained network monitoring |
| `suspend fun linked(configURL: URL, actrType: ActrType, workload: DynamicWorkload): ActrNode` | URL-based linked overload |
| `suspend fun linkedWithMonitoring(configURL, actrType, workload, context, scope, onNetworkStatusLog): ActrNode` | URL-based monitored linked overload |

**Instance methods:**

| Method | Description |
|--------|-------------|
| `suspend fun start(): ActrRef` | Start the actr, returns a running reference retaining the workload |
| `suspend fun createNetworkEventHandle(): NetworkEventHandle` | Create a handle for platform network event callbacks |
| `fun onAppBackground()` | Forward background transition to retained monitor, if present |
| `fun onAppForeground()` | Forward foreground transition to retained monitor, if present |
| `fun cleanupConnections(reason = MANUAL_RESET)` | Request cleanup through retained monitor, if present |
| `fun forceReconnect(reason = MANUAL_RECONNECT)` | Request forced reconnect through retained monitor, if present |
| `fun triggerNetworkCheck()` | Force a network snapshot through retained monitor, if present |
| `fun getCurrentNetworkStatus(): String?` | Return retained monitor status, if present |
| `suspend fun <T> withStartedActr(block: suspend (ActrRef) -> T): T` | Execute a block with auto-shutdown on exit |
| `fun close()` | Release native resources (implements `AutoCloseable`) |

**Top-level convenience functions:**

| Function | Description |
|----------|-------------|
| `suspend fun createActrNode(configPath, packagePath, observers: RuntimeObservers? = null): ActrNode` | Alias for `ActrNode.fromPackageFile` |
| `suspend fun createActrNodeWithMonitoring(configPath, packagePath, context, scope, onNetworkStatusLog, observers: RuntimeObservers? = null): ActrNode` | Alias for `ActrNode.fromPackageFileWithMonitoring` |
| `suspend fun linked(configPath, actrType, workload): ActrNode` | Alias for `ActrNode.linked` |
| `suspend fun linkedWithMonitoring(configPath, actrType, workload, context, scope, onNetworkStatusLog): ActrNode` | Alias for `ActrNode.linkedWithMonitoring` |

---

### ActrRef

High-level wrapper around the generated `ActrRefWrapper`. Retains `DynamicWorkload` to prevent GC.

| Method | Description |
|--------|-------------|
| `fun actrId(): ActrId` | Get the actr's unique identifier |
| `suspend fun call(routeKey: String, payloadType: PayloadType, requestPayload: ByteArray, timeoutMs: Long): ByteArray` | Raw RPC call with full parameters |
| `suspend fun call(routeKey: String, requestPayload: ByteArray, payloadType = RPC_RELIABLE, timeoutMs = 30000L): ByteArray` | **Extension** — RPC with convenient parameter order and defaults |
| `suspend fun <Req, Resp> call(rpc: RpcRequest<Req, Resp>, request: Req, ...): Resp` | **Extension** — Type-safe RPC via `RpcRequest` contract |
| `suspend inline fun <Req, Resp> call(routeKey, request, serialize, deserialize, ...): Resp` | **Extension** — Inline type-safe RPC with lambdas |
| `suspend fun tell(routeKey: String, payloadType: PayloadType, messagePayload: ByteArray)` | Send a one-way message (fire-and-forget) |
| `suspend fun tell(routeKey: String, messagePayload: ByteArray, payloadType = RPC_RELIABLE)` | **Extension** — Tell with convenient parameter order and defaults |
| `suspend fun discover(targetType: ActrType, count: UInt): List<ActrId>` | Discover actrs by type |
| `suspend fun discover(typeString: String, count: UInt = 1u): List<ActrId>` | **Extension** — Discover by type string |
| `suspend fun discoverOne(typeString: String): ActrId?` | **Extension** — Discover single by type string |
| `suspend fun discoverOne(type: ActrType): ActrId?` | **Extension** — Discover single by ActrType |
| `fun isShuttingDown(): Boolean` | Check if actr is shutting down |
| `val isActive: Boolean` | Whether the actr reference is still valid |
| `fun shutdown()` | Trigger shutdown |
| `suspend fun waitForShutdown()` | Wait for shutdown to complete |
| `suspend fun stop()` | Shutdown + wait + close retained network resources |
| `fun onAppBackground()` | Forward background transition to retained monitor, if present |
| `fun onAppForeground()` | Forward foreground transition to retained monitor, if present |
| `fun cleanupConnections(reason = MANUAL_RESET)` | Request cleanup through retained monitor, if present |
| `fun forceReconnect(reason = MANUAL_RECONNECT)` | Request forced reconnect through retained monitor, if present |
| `fun triggerNetworkCheck()` | Force a network snapshot through retained monitor, if present |
| `fun getCurrentNetworkStatus(): String?` | Return retained monitor status, if present |
| `suspend fun awaitShutdown()` | **Extension** — Alias for `waitForShutdown()` |
| `fun close()` | Release native resources |
| `suspend fun callCatching(...): Result<ByteArray>` | **Extension** — Result-wrapped RPC call |
| `suspend fun discoverCatching(typeString, count): Result<List<ActrId>>` | **Extension** — Result-wrapped discovery |

---

### RpcRequest<Req, Resp>

Type-safe RPC contract interface. Implement once per RPC method for compile-time type safety.
Generated Kotlin actr files emit one `RpcRequest` object per service method,
including route key, payload lane, and protobuf codecs.

```kotlin
interface RpcRequest<Req, Resp> {
    val routeKey: String
    val payloadType: PayloadType
    fun serializeRequest(request: Req): ByteArray
    fun deserializeResponse(bytes: ByteArray): Resp
}
```

**Extension functions:**

```kotlin
// Interface-based call
suspend fun <Req, Resp> ActrRef.call(
    rpc: RpcRequest<Req, Resp>,
    request: Req,
    timeoutMs: Long = 30000L,
): Resp

// Inline lambda-based call (no RpcRequest object needed)
suspend inline fun <Req, Resp> ActrRef.call(
    routeKey: String,
    request: Req,
    payloadType: PayloadType = RPC_RELIABLE,
    timeoutMs: Long = 30000L,
    crossinline serialize: (Req) -> ByteArray,
    crossinline deserialize: (ByteArray) -> Resp,
): Resp
```

---

### ActrContext

Context passed to workload callbacks. Provides methods for inter-actr communication from within a workload.

**Generated methods (from UniFFI):**

| Method | Description |
|--------|-------------|
| `suspend fun callRaw(target, routeKey, payloadType, payload, timeoutMs): ByteArray` | Raw RPC call |
| `suspend fun tellRaw(target, routeKey, payloadType, payload)` | Fire-and-forget message |
| `suspend fun discover(targetType: ActrType): ActrId` | Discover remote actrs |
| `suspend fun sendDataChunk(target, chunk, payloadType)` | Send a data chunk |
| `suspend fun registerStream(streamId, callback)` | Register a data stream callback |
| `suspend fun unregisterStream(streamId)` | Unregister a data stream |
| `suspend fun registerMediaTrack(trackId, callback)` | Register a media track callback |
| `suspend fun unregisterMediaTrack(trackId)` | Unregister a media track |

**DSL convenience extensions:**

```kotlin
// Convenience call with defaults (RPC_RELIABLE, 30s timeout)
suspend fun ActrContext.call(
    target: ActrId,
    routeKey: String,
    payload: ByteArray,
    payloadType: PayloadType = RPC_RELIABLE,
    timeoutMs: Long = 30000L,
): ByteArray
```

---

### Application-facing aliases

The DSL centralizes its public aliases in `Aliases.kt`. Application code should use these names
instead of importing transport-oriented types from the generated package:

| Type | Purpose |
|------|---------|
| `ActrContext` | Workload and observer callback context |
| `RpcEnvelope` | Incoming RPC route, payload, and request identifier |
| `Workload` | Lifecycle and dispatch callback interface |
| `ErrorEvent` / `ErrorCategory` | Runtime error details and classification |
| `CredentialEvent` / `BackpressureEvent` | Credential and mailbox events |
| `PeerEvent` / `WebRtcPeerStatus` | Peer identity and WebRTC readiness |
| `SignalingObserver` | Signaling lifecycle callbacks |
| `WebSocketObserver` / `WebRtcObserver` | Peer transport callbacks |
| `CredentialObserver` / `MailboxObserver` | Credential and mailbox callbacks |

---

### Workload

Application-facing callback interface for Kotlin-native workloads:

```kotlin
interface Workload {
    suspend fun onStart(ctx: ActrContext)
    suspend fun onReady(ctx: ActrContext)
    suspend fun onStop(ctx: ActrContext)
    suspend fun onError(ctx: ActrContext, event: ErrorEvent)
    suspend fun dispatch(ctx: ActrContext, envelope: RpcEnvelope): ByteArray
}
```

**Workload abstractions:**

| Class | Description |
|-------|-------------|
| `SimpleWorkload` | Concrete workload with DataChunk channel support, target server routing, and handler hooks |
| `RoutedWorkload` | Abstract base class with target server routing — subclass and override lifecycle hooks |
| `WorkloadBuilder` | DSL builder: `workload { type = ...; onStart { }; onStop { } }` |

**Factory functions:**

```kotlin
// DSL builder
inline fun workload(builder: WorkloadBuilder.() -> Unit): SimpleWorkload

// Composite workload with optional observers
fun dynamicWorkload(
    lifecycle: Workload,
    signaling: SignalingObserver? = null,
    websocket: WebSocketObserver? = null,
    webrtc: WebRtcObserver? = null,
    credential: CredentialObserver? = null,
    mailbox: MailboxObserver? = null,
): DynamicWorkload
```

- `DynamicWorkload` is the application-facing composite workload type.

---

### RuntimeObservers (package-backed)

Host-side observers for a package-backed runtime. Unlike [`DynamicWorkload`](#workload)
observers (which belong to a Kotlin-owned linked workload), `RuntimeObservers` let a
mobile shell observe transport readiness while the `.actr` package guest keeps owning
actr dispatch.

**Application-facing types:**

- `RuntimeObservers` bundles optional host-side callbacks.
- `PeerEvent` identifies the peer and its current transport state.
- `WebRtcPeerStatus` reports WebRTC send readiness.

**Factory:**

```kotlin
fun runtimeObservers(
    signaling: SignalingObserver? = null,
    websocket: WebSocketObserver? = null,
    webrtc: WebRtcObserver? = null,
    credential: CredentialObserver? = null,
    mailbox: MailboxObserver? = null,
): RuntimeObservers
```

Pass the result to any package-backed factory (`fromPackageFile`,
`fromPackageFileWithMonitoring`, `createActrNode`, `createActrNodeWithMonitoring`).
When `observers` is non-null the node uses the observer-aware native constructor
(`newFromPackageFileWithObservers`). The `ActrNode` and `ActrRef` retain the
`RuntimeObservers` as a defense-in-depth measure mirroring `retainedWorkload` —
UniFFI's callback handle map is what actually keeps the host callbacks alive, so
this retention is not required for callback liveness.

**`PeerEvent.status`:** `WebRtcPeerStatus` (`IDLE`, `CONNECTING`, `CONNECTED`,
`RECOVERING`) for WebRTC peers; `null` for WebSocket peers and old compatibility
paths where send-readiness does not apply. `PeerEvent.relayed` is `true` for
TURN-relayed WebRTC, `false` for direct P2P, and `null` for WebSocket.

---

### Types

#### ActrType

Actr type identifier (publisher/program@version).

```kotlin
// Factory functions
fun actrType(publisher: String, name: String, version: String): ActrType
inline fun actrType(builder: ActrTypeBuilder.() -> Unit): ActrType
fun String.toActrType(): ActrType

// Extensions
fun ActrType.toTypeString(): String          // "publisher/program@version"
fun ActrType.matches(typeString: String): Boolean
```

#### ActrId

Actr identifier (Realm name + Actr serial).

```kotlin
// Factory
inline fun actrId(builder: ActrIdBuilder.() -> Unit): ActrId

// Extensions
val ActrId.realmId: String      // RealmId part of the Realm name
fun ActrId.toFullString(): String  // "<serial_hex>.<realm_id>@<domain>"
```

#### DataChunk

Streaming data chunk with metadata.

```kotlin
// Factory
inline fun dataChunk(builder: DataChunkBuilder.() -> Unit): DataChunk

// Extensions
fun DataChunk.getMetadata(key: String): String?
fun DataChunk.hasMetadata(key: String): Boolean
fun DataChunk.metadataMap(): Map<String, String>
```

---

### Manifest

Typed access to `actr.toml` manifest files — resolve package identity and dependency
types without hardcoding `"publisher/program@version"` strings.

#### Manifest class

The recommended Kotlin entry point. Construct with a `Path`, `File`, or raw path
string, then query package type, dependency aliases, and resolved dependency types.

```kotlin
class Manifest(manifestPath: String) {
    fun packageType(): ActrType
    fun resolveDependency(alias: String): ActrType
    fun dependencyAliases(): List<String>

    companion object {
        fun from(path: Path): Manifest
        fun from(file: File): Manifest
    }
}
```

**Example:**

```kotlin
val manifest = Manifest.from(Path.of("/app/actr.toml"))
val myType = manifest.packageType()          // ActrType of [package]
val aliases = manifest.dependencyAliases()   // List of all dependency aliases
val echoType = manifest.resolveDependency("EchoService")  // Resolved ActrType
```

#### Top-level functions

Path/File overloads of the raw UniFFI bindings:

```kotlin
// Package type
fun resolveManifestPackageActrType(manifestPath: String): ActrType
fun resolveManifestPackageActrType(manifestPath: Path): ActrType
fun resolveManifestPackageActrType(manifestFile: File): ActrType

// Dependency resolution
fun resolveManifestDependency(manifestPath: String, dependencyAlias: String): ActrType
fun resolveManifestDependency(manifestPath: Path, dependencyAlias: String): ActrType
fun resolveManifestDependency(manifestFile: File, dependencyAlias: String): ActrType

// Alias list
fun resolveManifestDependencyAliasList(manifestPath: String): List<String>
fun resolveManifestDependencyAliasList(manifestPath: Path): List<String>
fun resolveManifestDependencyAliasList(manifestFile: File): List<String>
```

**Error handling:** All manifest functions throw `ActrException.Config` when the
manifest file cannot be parsed, a dependency alias is not found, or a dependency
lacks an `actr_type` field.

**Underlying FFI:** These functions wrap `io.actrium.actr.resolveManifestDependency`,
`resolveManifestDependencyAliasList`, and `resolveManifestPackageActrType` from the
UniFFI-generated layer, which call into the Rust `actr_config` manifest parser.

---

### NetworkEventHandle

Type alias: `typealias NetworkEventHandle = NetworkEventHandleWrapper`

Methods for notifying the runtime about platform events:

| Method | Description |
|--------|-------------|
| `suspend fun handleNetworkPathChanged(snapshot: NetworkSnapshot): NetworkEventResult` | Notify of network connectivity change |
| `suspend fun handleAppLifecycleChanged(state: AppLifecycleState): NetworkEventResult` | Notify of foreground/background transition |
| `suspend fun cleanupConnections(reason: CleanupReason): NetworkEventResult` | Request connection cleanup |
| `suspend fun forceReconnect(reason: ReconnectReason): NetworkEventResult` | Request forced reconnection |

**Result-wrapped extensions:**

```kotlin
suspend fun NetworkEventHandle.handleNetworkPathChangedCatching(snapshot): Result<NetworkEventResult>
suspend fun NetworkEventHandle.handleAppLifecycleChangedCatching(state): Result<NetworkEventResult>
suspend fun NetworkEventHandle.cleanupConnectionsCatching(reason): Result<NetworkEventResult>
suspend fun NetworkEventHandle.forceReconnectCatching(reason): Result<NetworkEventResult>
```

---

### NetworkMonitor (Android)

Android-specific network and lifecycle monitoring. Monitored `ActrNode`
factories are the recommended entry point because they retain the network event
handle and monitor for the node lifetime.

```kotlin
// Recommended monitored factory
val node = ActrNode.linkedWithMonitoring(
    configPath = "config.toml",
    actrType = actrType,
    workload = workload,
    context = this,
    scope = lifecycleScope,
)

// Manual setup (node already created)
fun ActrNode.createNetworkMonitor(
    context: Context,
    scope: CoroutineScope,
    onNetworkStatusLog: ((String) -> Unit)? = null,
): NetworkMonitor

// Lazy setup (node created after monitor)
NetworkMonitor.create(
    context: Context,
    scope: CoroutineScope,
    getSystem: () -> ActrNode?,
    onNetworkStatusLog: ((String) -> Unit)? = null,
): NetworkMonitor
```

**Lifecycle methods:**

| Method | Description |
|--------|-------------|
| `fun startMonitoring()` | Start listening for network/lifecycle events |
| `fun stopMonitoring()` | Stop listening |
| `fun onAppBackground()` | Manually notify background transition |
| `fun onAppForeground()` | Manually notify foreground transition |
| `fun triggerNetworkCheck()` | Force a network status re-evaluation |

**Query methods:**

| Method | Description |
|--------|-------------|
| `fun isConnected(): Boolean` | Any network connectivity |
| `fun isWifi(): Boolean` | Connected via WiFi |
| `fun isCellular(): Boolean` | Connected via cellular |
| `fun isVpn(): Boolean` | Connected via VPN |
| `fun isEthernet(): Boolean` | Connected via Ethernet |
| `fun isNetworkExpensive(): Boolean` | Network is metered |
| `fun isNetworkConstrained(): Boolean` | Network is congested |
| `fun getCurrentNetworkStatus(): String` | Human-readable network status description |

---

### ActrException

Sealed class with 12 protocol variants mirroring `actr_protocol::ActrError`,
plus the binding-local `Config` variant.

| Variant | Description |
|---------|-------------|
| `Unavailable(msg)` | Peer or service unavailable |
| `TimedOut` | Request timed out |
| `NotFound(msg)` | Actr or route not found |
| `PermissionDenied(msg)` | Access denied |
| `InvalidArgument(msg)` | Invalid request parameters |
| `UnknownRoute(msg)` | Route not recognized |
| `DependencyNotFound(serviceName, detail)` | Required dependency missing |
| `DecodeFailure(msg)` | Payload deserialization failed |
| `NotImplemented(msg)` | Feature not implemented |
| `Internal(msg)` | Internal runtime error |
| `DeliveryUncertain(operationId, causeDetail)` | The send may have entered the transport; do not retry automatically |
| `Config(msg)` | Configuration error |

**Extension properties:**

| Property | Description |
|----------|-------------|
| `userMessage: String` | Human-readable error description |
| `isTimeout: Boolean` | True for `TimedOut` |
| `isConnectionError: Boolean` | True for `Unavailable` |
| `isRecoverable: Boolean` | True if `ErrorKind.TRANSIENT`; retry only when the operation is explicitly idempotent |
| `kind: ErrorKind` | Fault domain: `TRANSIENT`, `CLIENT`, `INTERNAL`, or `CORRUPT` |
| `requiresDlq: Boolean` | True if `ErrorKind.CORRUPT` (route to dead-letter queue) |

---

### Retry Utilities

`ActrRef.call`, `tell`, and `sendDataChunk` already consume the framework's
readiness and transport retry budgets. Do not wrap those operations in a
second `withRetry` loop. Use `withRetry` only for an explicitly idempotent
operation outside the ACTR transport, and provide an explicit predicate.

```kotlin
data class RetryConfig(
    val maxAttempts: Int = 3,
    val initialDelayMs: Long = 1000,
    val maxDelayMs: Long = 10000,
    val factor: Double = 2.0,
)

// Retry an external idempotent operation with an explicit predicate
suspend fun <T> withRetry(
    maxAttempts: Int = 3,
    initialDelayMs: Long = 1000,
    maxDelayMs: Long = 10000,
    factor: Double = 2.0,
    shouldRetry: (Exception) -> Boolean = { it is ActrException && it.isRecoverable },
    block: suspend () -> T,
): T

// Retry with config object
suspend fun <T> withRetry(
    config: RetryConfig,
    shouldRetry: (Exception) -> Boolean = { it is ActrException && it.isRecoverable },
    block: suspend () -> T,
): T
```

---

## Low-Level API (Generated Bindings)

The low-level API is in `io.actrium.actr` and consists of UniFFI-generated bindings directly from the Rust codebase. In most cases, use the high-level DSL API instead.

### Key Generated Classes

| Class | Description |
|-------|-------------|
| `ActrNode` (in `io.actrium.actr`) | Raw node — use `ActrNode` from DSL layer instead |
| `ActrRefWrapper` | Raw actr reference — use `ActrRef` from DSL layer instead |
| `ContextBridge` | Workload context (same class used in both layers) |
| `DynamicWorkload` | Raw composite workload |
| `NetworkEventHandleWrapper` | Raw network event handle |
| `OpusEncoder` | Opus audio encoder |

### Key Generated Structs

| Struct | Fields |
|--------|--------|
| `ActrType` | `publisher: String`, `name: String`, `version: String` |
| `ActrId` | `realm: String` (Realm name, `<realm_id>@<domain>`), `serialNumber: ULong` |
| `DataChunk` | `streamId: String`, `sequence: ULong`, `payload: ByteArray`, `metadata: List<MetadataEntry>`, `timestampMs: Long?` |
| `MetadataEntry` | `key: String`, `value: String` |
| `RpcEnvelopeBridge` | `routeKey: String`, `payload: ByteArray`, `requestId: String`, `timeoutMs: Long` |
| `NetworkSnapshot` | `sequence: ULong`, `availability: NetworkAvailability`, `transport: NetworkTransportFlags`, `isExpensive: Boolean`, `isConstrained: Boolean` |
| `NetworkTransportFlags` | `wifi: Boolean`, `cellular: Boolean`, `ethernet: Boolean`, `vpn: Boolean`, `other: Boolean` |
| `NetworkEventResult` | `event: NetworkEvent`, `success: Boolean`, `error: String?`, `durationMs: ULong` |
| `ErrorEventBridge` | `source: String`, `category: ErrorCategoryBridge`, `context: String`, `timestampMs: Long` |
| `BackpressureEventBridge` | `queueLen: ULong`, `threshold: ULong` |
| `CredentialEventBridge` | `newExpiryMs: Long` |
| `PeerEventBridge` | `peer: ActrId`, `relayed: Boolean?`, `status: WebRtcPeerStatusBridge?` |
| `MediaSample` | `trackId: String`, `data: ByteArray`, `timestampUs: ULong` |

### Key Generated Enums

| Enum | Variants |
|------|----------|
| `PayloadType` | `RPC_RELIABLE`, `RPC_SIGNAL`, `STREAM_RELIABLE`, `STREAM_LATENCY_FIRST`, `MEDIA_RTP` |
| `ErrorKind` | `TRANSIENT`, `CLIENT`, `INTERNAL`, `CORRUPT` |
| `ErrorCategoryBridge` | `HANDLER_PANIC`, `HANDLER_ERROR`, `SIGNALING_FAILURE`, `TRANSPORT_FAILURE`, `DATA_CHUNK_DELIVERY_UNCERTAIN` |
| `NetworkAvailability` | `UNKNOWN`, `AVAILABLE`, `UNAVAILABLE` |
| `AppLifecycleState` | `Background`, `Foreground(backgroundDurationMs)` |
| `CleanupReason` | `APP_TERMINATING`, `USER_LOGOUT`, `STALE_CONNECTION_SUSPECTED`, `MANUAL_RESET` |
| `ReconnectReason` | `NETWORK_PATH_CHANGED`, `LONG_BACKGROUND`, `PROBE_FAILED`, `MANUAL_RECONNECT`, `STALE_CONNECTION_SUSPECTED` |
| `MediaType` | `AUDIO`, `VIDEO` |
| `WebRtcPeerStatusBridge` | `IDLE`, `CONNECTING`, `CONNECTED`, `RECOVERING` |

### Observer Callback Interfaces

| Interface | Methods | Purpose |
|-----------|---------|---------|
| `SignalingObserverBridge` | `onConnecting(ctx?)`, `onConnected(ctx?)`, `onDisconnected(ctx)` | Signaling layer events |
| `WebSocketObserverBridge` | `onConnecting(ctx, event)`, `onConnected(ctx, event)`, `onDisconnected(ctx, event)` | WebSocket peer events |
| `WebRtcObserverBridge` | `onConnecting(ctx, event)`, `onConnected(ctx, event)`, `onDisconnected(ctx, event)` | WebRTC peer events |
| `CredentialObserverBridge` | `onRenewed(ctx, event)`, `onExpiring(ctx, event)` | Credential lifecycle |
| `MailboxObserverBridge` | `onBackpressure(ctx, event)` | Mailbox backpressure |
| `DataChunkCallback` | `onStream(chunk, sender)` | Incoming data chunk |
| `MediaTrackCallback` | `onSample(sample, sender)` | Incoming media sample |

### Free Functions

| Function | Description |
|----------|-------------|
| `actrErrorKind(e: ActrException): ErrorKind` | Classify fault domain |
| `actrErrorIsRetryable(e: ActrException): Boolean` | Check if transient/retryable |
| `actrErrorRequiresDlq(e: ActrException): Boolean` | Check if corrupt (dead-letter queue) |

## Error message contract

`ActrException.message` uses Rust `ActrError::Display` for every variant,
including `TimedOut` (`timed out`) and errors with multiple fields. For example,
`Internal("unknown text: unknown")` displays `internal error: unknown text: unknown`.
Fields such as `msg`, the error variant, and retry classification remain available.
The message getter calls native `actrErrorMessage`, so bindings and `libactr.so`
must come from the same SDK version. If native loading or initialization fails,
it falls back to the same text formatted from the variant fields in Kotlin.
Message and logging access are safe in JVM tests without a native library;
native integration tests run on Android with the matching library.
The separate `userMessage` convenience property retains its existing UI wording.

Binding generation runs `scripts/actr/patch-error-messages.py`; invoke it after
any manual UniFFI generation too. It rejects missing exports and template drift.
