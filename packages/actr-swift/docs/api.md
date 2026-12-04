# Actr API Reference

This document provides a comprehensive overview of the Actr API, organized into Low Level and High Level APIs.

## Overview

Actr provides two levels of API abstraction:

- **Low Level API** (`Actr` module): Direct FFI bindings to the Rust `actr` crate, providing fine-grained control
- **High Level API** (`Actr` module): Swift-friendly wrappers with type safety and concurrency guarantees

## Mobile Lifecycle Observability

Host apps can pass `MobileLifecycleObserver` instances to either high-level
`ActrNode.from` or `ActrNode.linked`. The observer receives structured network
and app-lifecycle events, including path observations, material path changes,
background/foreground transitions, monitor lifetime, and native event-delivery
outcomes. Delivery outcomes cover completed sends, failed sends (with the
error description), and events discarded because the delivery gate had already
closed (with the discarded payload). Existing node factories remain
source-compatible; the observer argument is additive.

Callbacks may fire on internal monitor queues or detached delivery tasks, so
observer implementations must be safe to call from any thread. Nodes hold
mobile lifecycle observers weakly, so the host must retain each observer for
as long as it wants to receive callbacks.

```swift
final class RemoteMobileLogger: MobileLifecycleObserver, @unchecked Sendable {
    func onMobileLifecycleEvent(_ event: MobileLifecycleEvent) {
        // Forward the structured event to the host logging/OTLP pipeline.
    }
}

let mobileLogger = RemoteMobileLogger() // Retain for the node/reference lifetime.
let node = try await ActrNode.linked(
    config: configPath,
    type: actrType,
    workload: workload,
    mobileLifecycleObservers: [mobileLogger]
)
```

## Low Level API

The Low Level API is located in the `Actr` module and consists of UniFFI-generated bindings directly from the Rust codebase. These APIs provide direct access to the underlying Rust implementation.

### Core Wrapper Types

#### `ActrNode` (low-level, from `ActrBindings`)

Node-level wrapper for creating and starting package-backed ACTR nodes.

**Methods:**

- `static func newFromPackageFile(configPath: String, packagePath: String) async throws -> ActrNode`
  - Creates a new ACTR node from a TOML configuration file and a `.actr` package file
  - **Parameters:**
    - `configPath`: Path to the TOML configuration file
    - `packagePath`: Path to the `.actr` package file
  - **Returns:** An `ActrNode` instance (low-level `ActrBindings.ActrNode`)
  - **Throws:** `ActrError.Config` if the configuration is invalid

- `static func newFromPackageFileWithObservers(configPath: String, packagePath: String, observers: RuntimeObservers) async throws -> ActrNode`
  - Creates a package-backed ACTR node and installs host-side runtime observers
  - **Parameters:**
    - `configPath`: Path to the TOML configuration file
    - `packagePath`: Path to the `.actr` package file
    - `observers`: Optional observer categories bundled in a `RuntimeObservers` object
  - **Returns:** An `ActrNode` instance (low-level `ActrBindings.ActrNode`)
  - **Throws:** `ActrError.Config` if the configuration is invalid

- `func createNetworkEventHandle() throws -> NetworkEventHandleWrapper`
  - Creates a network event handle for platform callbacks before startup
  - **Returns:** A `NetworkEventHandleWrapper` instance
  - **Throws:** `ActrError` if the runtime node is unavailable

- `func start() async throws -> ActrRefWrapper`
  - Starts the package-backed actr and returns a running reference
  - **Returns:** An `ActrRefWrapper` instance
  - **Throws:** `ActrError` if startup fails

#### `ActrRefWrapper`

Wrapper for a reference to a running actr. Provides methods for RPC calls, discovery, and lifecycle management.

**Methods:**

- `func actrId() -> ActrId`
  - Gets the actr's unique identifier
  - **Returns:** The actr's `ActrId`

- `func call(routeKey: String, payloadType: PayloadType, requestPayload: Data, timeoutMs: Int64) async throws -> Data`
  - Performs an RPC call to a remote actr via the RPC proxy mechanism
  - **Parameters:**
    - `routeKey`: RPC route key (e.g., "echo.EchoService/Echo")
    - `payloadType`: Payload transmission type (e.g., `.rpcReliable`, `.rpcSignal`)
    - `requestPayload`: Request payload bytes (protobuf encoded)
    - `timeoutMs`: Timeout in milliseconds
  - **Returns:** Response payload bytes (protobuf encoded)
  - **Throws:** `ActrError.Internal` if the call fails

- `func discover(targetType: ActrType, count: UInt32) async throws -> [ActrId]`
  - Discovers actrs of the specified type
  - **Parameters:**
    - `targetType`: The type of actr to discover
    - `count`: Maximum number of actrs to discover
  - **Returns:** Array of discovered actr IDs
  - **Throws:** `ActrError` if discovery fails

- `func tell(routeKey: String, payloadType: PayloadType, messagePayload: Data) async throws`
  - Sends a one-way message without expecting a response
  - **Parameters:**
    - `routeKey`: RPC route key (e.g., "echo.EchoService/Echo")
    - `payloadType`: Payload transmission type (e.g., `.rpcReliable`, `.rpcSignal`)
    - `messagePayload`: Message payload bytes (protobuf encoded)
  - **Throws:** `ActrError` if sending fails

- `func isShuttingDown() -> Bool`
  - Checks if the actr is currently shutting down
  - **Returns:** `true` if shutting down, `false` otherwise

- `func shutdown()`
  - Triggers actr shutdown (non-blocking)

- `func waitForShutdown() async`
  - Waits for the actr shutdown to complete

#### `ActrContext`

Protocol for workload-facing context values. Generated handlers accept
`any ActrContext`, which makes RPC dispatch code testable with injected fakes.

**Properties:**

- `var selfId: ActrId { get }`
- `var callerId: ActrId? { get }`
- `var requestId: String { get }`

**Methods:**

- `func callRaw(target: ActrId, routeKey: String, payloadType: PayloadType, payload: Data, timeoutMs: Int64) async throws(ActrError) -> Data`
  - Calls a remote actr via RPC
  - **Parameters:**
    - `target`: Target actr ID
    - `routeKey`: RPC route key
    - `payloadType`: Payload transmission type (e.g., `.rpcReliable`, `.rpcSignal`)
    - `payload`: Request payload bytes
    - `timeoutMs`: Timeout in milliseconds
  - **Returns:** Response payload bytes
  - **Throws:** `ActrError` if the call fails

- `func discover(targetType: ActrType) async throws(ActrError) -> ActrId`
  - Discovers a single actr of the specified type
  - **Parameters:**
    - `targetType`: The type of actr to discover
  - **Returns:** The discovered actr ID
  - **Throws:** `ActrError` if discovery fails

- `func log(level: LogLevel, msg: String)`
  - Emits a workload-scoped log record

- `func tellRaw(target: ActrId, routeKey: String, payloadType: PayloadType, payload: Data) async throws(ActrError)`
  - Sends a message to a remote actr without expecting a response (fire-and-forget)
  - **Parameters:**
    - `target`: Target actr ID
    - `routeKey`: Route key for the message
    - `payloadType`: Payload transmission type (e.g., `.rpcReliable`, `.rpcSignal`)
    - `payload`: Message payload bytes
  - **Throws:** `ActrError` if sending fails

`ActrContext` also exposes runtime stream and media helpers. Concrete `Context`
forwards these operations to the runtime; custom test contexts can rely on the
default protocol implementations, which throw `ActrError.NotImplemented`.

- `func registerStream(streamId: String, callback: any DataChunkCallback) async throws(ActrError)`
  - Registers a `DataChunkCallback` for the specified stream ID
  - **Parameters:**
    - `streamId`: Stream identifier to associate with the callback
    - `callback`: Callback interface invoked on incoming stream chunks
  - **Throws:** `ActrError` if registration fails

- `func unregisterStream(streamId: String) async throws(ActrError)`
  - Unregisters a `DataChunkCallback` for the specified stream ID
  - **Parameters:**
    - `streamId`: Stream identifier to unregister
  - **Throws:** `ActrError` if unregistration fails

- `func sendDataChunk(target: ActrId, chunk: DataChunk, payloadType: PayloadType) async throws(ActrError)`
  - Sends a data chunk to a remote actr
  - **Parameters:**
    - `target`: Target actr ID
    - `chunk`: Data chunk to send
    - `payloadType`: Stream transmission type (e.g., `.streamReliable`, `.streamLatencyFirst`)
  - **Throws:** `ActrError` if sending fails

- `func addMediaTrack(target: ActrId, trackId: String, codec: String, mediaType: String) async throws(ActrError)`
  - Adds a media track to a remote actr
  - **Parameters:**
    - `target`: Target actr ID
    - `trackId`: Track identifier
    - `codec`: Media codec name
    - `mediaType`: Runtime media type name
  - **Throws:** `ActrError` if sending fails

- `func removeMediaTrack(target: ActrId, trackId: String) async throws(ActrError)`
  - Removes a media track from a remote actr
  - **Parameters:**
    - `target`: Target actr ID
    - `trackId`: Track identifier
  - **Throws:** `ActrError` if unregistration fails

- `func sendMediaSample(target: ActrId, trackId: String, sample: MediaSample) async throws(ActrError)`
  - Sends a media sample to a remote actr
  - **Parameters:**
    - `target`: Target actr ID
    - `trackId`: Track identifier
    - `sample`: Media sample payload and metadata
  - **Throws:** `ActrError` if sending fails

- `func registerMediaTrack(trackId: String, callback: any MediaTrackCallback) async throws(ActrError)`
  - Registers a `MediaTrackCallback` for the specified track ID
  - **Parameters:**
    - `trackId`: Track identifier to associate with the callback
    - `callback`: Callback interface invoked on incoming media samples
  - **Throws:** `ActrError` if registration fails

- `func unregisterMediaTrack(trackId: String) async throws(ActrError)`
  - Unregisters a `MediaTrackCallback` for the specified track ID
  - **Parameters:**
    - `trackId`: Track identifier to unregister
  - **Throws:** `ActrError` if unregistration fails

#### Runtime Observers

Package-backed hosts can install observer callbacks without implementing actr
dispatch:

```swift
final class RTCObserver: WebRTCObserver {
    func onConnecting(ctx: Context, event: PeerEvent) async {}
    func onConnected(ctx: Context, event: PeerEvent) async {}
    func onDisconnected(ctx: Context, event: PeerEvent) async {}
}

let observers = runtimeObservers(webrtc: RTCObserver())
```

`SignalingObserver.onConnected` means the runtime is connected to the
signaling service. It does **not** mean a target actr is send-ready.
`WebRTCObserver.onConnected(ctx:event:)` is an observational status signal for
the peer in `event.peer`; it is not a send permit and must not be used to replay
saved user intent. Call, Tell, and StreamReliable operations wait for a usable
route inside the framework and consume one operation deadline.

### Data Types

#### `ActrId`

Actr identifier structure.

```swift
public struct ActrId: Equatable, Hashable {
    public var realm: String  // Realm name, `<realm_id>@<domain>`
    public var serialNumber: UInt64
}
```

#### `ActrType`

Actr type identifier (publisher + name).

```swift
public struct ActrType: Equatable, Hashable {
    public var publisher: String
    public var name: String
}
```

#### `PayloadType`

Payload routing hints for RPC and streaming messages.

```swift
public enum PayloadType: Int32, Sendable {
    case rpcReliable = 0
    case rpcSignal = 1
    case streamReliable = 2
    case streamLatencyFirst = 3
    case mediaRtp = 4
}
```

#### `DataChunk`

Data chunk structure for fast-path streaming.

```swift
public struct DataChunk: Equatable, Hashable {
    // Contains stream_id, sequence, payload, metadata, timestamp
}
```

#### `MetadataEntry`

Metadata entry for data streams.

```swift
public struct MetadataEntry: Equatable, Hashable {
    // Key-value metadata pair
}
```

#### `RpcEnvelopeBridge`

Envelope passed to workloads when dispatching inbound RPC messages. `timeoutMs`
is the request deadline in milliseconds; responses and tells carry zero.

```swift
public struct RpcEnvelopeBridge: Sendable {
    public let routeKey: String
    public let payload: Data
    public let requestId: String
    public let timeoutMs: Int64
}
```

#### `Realm`

Realm identifier.

```swift
public struct Realm: Equatable, Hashable {
    // Realm identifier
}
```

#### `ActrError`

Error type for ACTR operations. It mirrors the generated
`actr_protocol::ActrError` cases, with one binding-local variant (`Config`) for
pre-protocol configuration failures. `DeliveryUncertain` is non-retryable and
retains the operation ID and cause for caller policy and diagnostics.

```swift
public enum ActrError: Swift.Error, Equatable, Hashable {
    // Transient — retry with backoff
    case Unavailable(msg: String)
    case ConnectionNotReady(info: ConnectionNotReadyInfo)
    case TimedOut

    // Client — fail fast
    case NotFound(msg: String)
    case PermissionDenied(msg: String)
    case InvalidArgument(msg: String)
    case UnknownRoute(msg: String)
    case DependencyNotFound(serviceName: String, message: String)

    // Corrupt — route to Dead Letter Queue
    case DecodeFailure(msg: String)

    // Internal — framework bug / panic
    case NotImplemented(msg: String)
    case Internal(msg: String)

    // The send may have entered the transport; do not retry automatically
    case DeliveryUncertain(operationId: String, cause: String)

    // Binding-local (pre-protocol)
    case Config(msg: String)
}
```

`ConnectionNotReady` remains available for terminal, stale-context, and
fail-fast paths. For ordinary Call, Tell, and StreamReliable operations, the
framework waits for a usable route within the operation deadline, so application
code should not retain a payload for a Hook callback or arm a fallback timer.
`ConnectionNotReadyInfo.retryAfterMs` is a legacy probe hint, not an
authoritative readiness signal. If the framework cannot prove whether bytes
entered the transport, it reports an uncertain-delivery result; callers must
not automatically replay that operation.

Classification helpers (free functions, not methods — UniFFI limitation):

```swift
let kind: ErrorKind = actrErrorKind(err)             // .transient / .client / .internal / .corrupt
let retry: Bool = actrErrorIsRetryable(err)          // true iff kind == .transient
let dlq: Bool = actrErrorRequiresDlq(err)            // true iff kind == .corrupt
```

## High Level API

The High Level API is located in the `Actr` module and provides Swift-friendly wrappers with improved type safety, concurrency guarantees, and Protobuf integration.

### Core Types

#### `ActrNode`

High-level entry point for creating and starting a package-backed ACTR node. This is a `Sendable` class, making it safe to pass across concurrency boundaries.

**Methods:**

- `static func from(packageConfig path: String, packagePath: String, observers: RuntimeObservers? = nil) async throws -> ActrNode`
  - Creates a node from a TOML config file path and `.actr` package path
  - **Parameters:**
    - `path`: Path to the TOML configuration file
    - `packagePath`: Path to the `.actr` package file
    - `observers`: Optional host-side runtime observers for package-backed nodes
  - **Returns:** An `ActrNode` instance
  - **Throws:** `ActrError.Config` if the configuration is invalid

- `static func from(packageConfig configURL: URL, packageURL: URL, observers: RuntimeObservers? = nil) async throws -> ActrNode`
  - Creates a node from TOML config and `.actr` package URLs
  - **Parameters:**
    - `configURL`: File URL to the TOML configuration file
    - `packageURL`: File URL to the `.actr` package file
    - `observers`: Optional host-side runtime observers for package-backed nodes
  - **Returns:** An `ActrNode` instance
  - **Throws:** `ActrError.Config` if the URL is not a file URL or configuration is invalid

- `func start() async throws -> ActrRef`
  - Starts the package-backed actr and returns a high-level actr reference
  - **Returns:** An `ActrRef` actr instance
  - **Throws:** `ActrError` if startup fails

#### `ActrRef`

A concurrency-safe reference to a running Actr. This is an `actor` type, providing automatic concurrency safety through Swift's actor isolation.

**Properties:**

- `var id: ActrId { get }`
  - Returns the actr ID of this running actr (read-only)

**Methods:**

- `func call<Req: RpcRequest>(_ message: Req, timeoutMs: Int64 = 30_000) async throws(ActrError) -> Req.Response`
  - Performs a type-safe Protobuf-based RPC call
  - **Type Parameters:**
    - `Req`: Request message type conforming to `RpcRequest`
  - **Parameters:**
    - `message`: Request message instance
    - `timeoutMs`: Timeout in milliseconds
  - **Returns:** Response message instance (`Req.Response`)
  - **Throws:** 
    - `ActrError.DecodeFailure` if Protobuf encoding or decoding fails
    - `ActrError` if the call fails
  - **Note:** This method uses `Req.payloadType` and automatically handles Protobuf serialization/deserialization

- `func discover(type: ActrType, limit: Int = 1) async throws -> [ActrId]`
  - Discovers actrs of the given type
  - **Parameters:**
    - `type`: The type of actr to discover
    - `limit`: Maximum number of actrs to discover (default: 1)
  - **Returns:** Array of discovered actr IDs (empty if limit is 0)
  - **Throws:**
    - `ActrError.Internal` if limit is invalid
  - **Note:** Uses Swift `Int` instead of `UInt32` for better ergonomics

- `func stop() async`
  - Shuts down the actr and waits for it to terminate
  - This is a non-throwing method that ensures clean shutdown

### Exposed Types

The following types are available in the `Actr` module. Public aliases are
centralized in `Sources/Actr/Aliases.swift`; application code should use the
Swift-facing names below.

- `ActrError`
- `ActrId`
- `ActrType`
- `PayloadType`
- `LogLevel`
- `Realm`
- `DataChunk`
- `DataChunkCallback`
- `MetadataEntry`
- `Context`
- `ActrContext`
- `RpcEnvelope`
- `Workload`
- `ErrorEvent`
- `ErrorCategory`
- `PeerEvent`
- `WebRTCPeerStatus`
- `CredentialEvent`
- `BackpressureEvent`
- `SignalingObserver`
- `WebSocketObserver`
- `WebRTCObserver`
- `CredentialObserver`
- `MailboxObserver`
- `RpcRequest` (built into `Actr`)

## API Comparison

| Feature | Low Level API | High Level API |
|---------|---------------|----------------|
| **Module** | `Actr` (FFI types) | `Actr` (high-level) |
| **RPC Calls** | `call()` with raw `Data` bytes | `call()` with type-safe Protobuf `Message` |
| **Concurrency Safety** | Manual management required | `ActrRef` is an `actor` type with automatic isolation |
| **Parameter Types** | Uses low-level types (e.g., `UInt32`) | Uses Swift-friendly types (e.g., `Int`) |
| **Error Handling** | Direct `ActrError` throwing | Same, but with better integration |
| **Protobuf Integration** | Manual serialization/deserialization | Automatic via generic constraints |
| **Use Case** | Direct FFI control, advanced scenarios | Daily development, recommended for most use cases |

## Usage Recommendations

### When to Use High Level API

- **Recommended for most use cases**: The High Level API provides better type safety, automatic Protobuf handling, and concurrency guarantees
- **Protobuf-based RPC**: When you're using Protobuf messages, the type-safe `call()` method eliminates serialization boilerplate
- **Swift concurrency**: The `ActrRef` actr type integrates seamlessly with Swift's structured concurrency

### When to Use Low Level API

- **Direct control**: When you need fine-grained control over the FFI layer
- **Custom serialization**: When you're not using Protobuf or need custom serialization logic
- **Advanced scenarios**: When you need access to features not yet exposed in the High Level API

## Example Usage

### High Level API Example

```swift
import Actr
import SwiftProtobuf

// Create node from config + package
let node = try await ActrNode.from(
    packageConfig: "/path/to/config.toml",
    packagePath: "/path/to/app.actr"
)

// Start the package-backed actr
let actrRef = try await node.start()

// Type-safe RPC call with Protobuf
let request = EchoRequest.with { $0.message = "Hello" }
let response: EchoResponse = try await actrRef.call(request)
print(response.reply)

// Discover actrs
let actrs = try await actrRef.discover(type: echoType, limit: 5)

// Clean shutdown
await actrRef.stop()
```

### Low Level API Example

```swift
import Actr
import ActrBindings

// Create node (low-level wrapper)
let node = try await ActrBindings.ActrNode.newFromPackageFile(
    configPath: "/path/to/config.toml",
    packagePath: "/path/to/app.actr"
)

// Start actr
let refWrapper = try await node.start()

// Raw RPC call with Data
let requestData = try request.serializedData()
let responseData = try await refWrapper.call(
    routeKey: "echo.EchoService/Echo",
    payloadType: .rpcReliable,
    requestPayload: requestData,
    timeoutMs: 30_000
)
let response = try EchoResponse(serializedBytes: responseData)

// Discover actrs
let actrs = try await refWrapper.discover(targetType: echoType, count: 5)

// Shutdown
refWrapper.shutdown()
await refWrapper.waitForShutdown()
```

## Additional Resources

- [Actr README](../README.md) - Package overview and build instructions
- [Echo App Example](../../echo-app/README.md) - Example iOS application using Actr

## Error message contract

Both `ActrBindings.ActrError.localizedDescription` and public
`Actr.ActrError.localizedDescription` use Rust `ActrError::Display`, matching
Kotlin's `ActrException.message` and TypeScript's native error payload message.
For example, an internal error containing `unknown text: unknown` displays
`internal error: unknown text: unknown`. Error cases and associated values remain
unchanged. The getter calls native `actrErrorMessage`; use bindings and native
libraries from the same SDK version. Match on cases rather than parsing text.

Binding generation runs `scripts/actr/patch-error-messages.py`; invoke it after
any manual UniFFI generation too.
