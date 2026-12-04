/** Simplified Workload interface and base implementations. */
package io.actrium.actr.dsl

import io.actrium.actr.ActrId
import io.actrium.actr.ActrType
import io.actrium.actr.DataChunk
import io.actrium.actr.PayloadType
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.launch
import java.util.concurrent.atomic.AtomicReference

fun dynamicWorkload(
    lifecycle: Workload,
    signaling: SignalingObserver? = null,
    websocket: WebSocketObserver? = null,
    webrtc: WebRtcObserver? = null,
    credential: CredentialObserver? = null,
    mailbox: MailboxObserver? = null,
): DynamicWorkload =
    DynamicWorkload(
        lifecycle = lifecycle,
        signaling = signaling,
        websocket = websocket,
        webrtc = webrtc,
        credential = credential,
        mailbox = mailbox,
    )

/**
 * Simple workload implementation that only needs type information.
 *
 * This is useful for client applications that don't need to handle incoming requests. Before making
 * RPC calls, you must set the target server ID using [setTargetServerId].
 *
 * Example:
 * ```kotlin
 * val workload = SimpleWorkload("acme/MyClient@1.0.0")
 * val node = createActrNode("actr.toml", "dist/app.actr")
 * val actrRef = node.start()
 *
 * // Discover and set target server before calling
 * val serverId = actrRef.discoverOne("acme:EchoService")
 * workload.setTargetServerId(serverId)
 *
 * // Now RPC calls will be routed to the correct server
 * val response = actrRef.call(serverId, "echo.EchoService.Echo", payload)
 * ```
 */
open class SimpleWorkload(
    private val type: ActrType,
    private val onStartHandler: suspend (ActrContext) -> Unit = {},
    private val onStopHandler: suspend (ActrContext) -> Unit = {},
    private val onReadyHandler: suspend (ActrContext) -> Unit = {},
    private val onErrorHandler: suspend (ActrContext, ErrorEvent) -> Unit = { _, _ -> },
) : Workload {
    /** Channel for sending DataChunk requests from UI to workload. */
    private val dataChunkChannel = Channel<DataChunkRequest>(Channel.UNLIMITED)

    /** Data class for DataChunk requests. */
    data class DataChunkRequest(
        val target: ActrId,
        val dataChunk: DataChunk,
    )

    /**
     * The target server ID for RPC calls. Must be set before making RPC calls via
     * [setTargetServerId].
     */
    private val targetServerId = AtomicReference<ActrId?>(null)

    /**
     * Create a SimpleWorkload from a type string.
     *
     * @param typeString Actr type in "publisher/program@version" format
     */
    constructor(
        typeString: String,
        onStartHandler: suspend (ActrContext) -> Unit = {},
        onStopHandler: suspend (ActrContext) -> Unit = {},
        onReadyHandler: suspend (ActrContext) -> Unit = {},
        onErrorHandler: suspend (ActrContext, ErrorEvent) -> Unit = { _, _ -> },
    ) : this(typeString.toActrType(), onStartHandler, onStopHandler, onReadyHandler, onErrorHandler)

    /** Create a SimpleWorkload with named parameters. */
    constructor(
        publisher: String,
        name: String,
        version: String,
        onStartHandler: suspend (ActrContext) -> Unit = {},
        onStopHandler: suspend (ActrContext) -> Unit = {},
        onReadyHandler: suspend (ActrContext) -> Unit = {},
        onErrorHandler: suspend (ActrContext, ErrorEvent) -> Unit = { _, _ -> },
    ) : this(
        ActrType(publisher = publisher, name = name, version = version),
        onStartHandler,
        onStopHandler,
        onReadyHandler,
        onErrorHandler,
    )

    /**
     * Set the target server ID for RPC calls.
     *
     * This must be called after discovering the server and before making RPC calls. The server ID
     * is obtained from [ActrRef.discoverOne] or [ActrRef.discover].
     *
     * @param serverId The target server's ActrId
     */
    fun setTargetServerId(serverId: ActrId) {
        targetServerId.set(serverId)
    }

    /** Get the current target server ID, or null if not set. */
    fun getTargetServerId(): ActrId? = targetServerId.get()

    /**
     * Send a DataChunk through the workload's context. This method is thread-safe and can be
     * called from UI threads.
     */
    suspend fun sendDataChunk(
        target: ActrId,
        dataChunk: DataChunk,
    ) {
        dataChunkChannel.send(DataChunkRequest(target, dataChunk))
    }

    override suspend fun onStart(ctx: ActrContext) {
        // Start a coroutine to handle DataChunk requests
        kotlinx.coroutines.CoroutineScope(kotlinx.coroutines.Dispatchers.Default).launch {
            for (request in dataChunkChannel) {
                try {
                    ctx.sendDataChunk(
                        request.target,
                        request.dataChunk,
                        PayloadType.STREAM_RELIABLE,
                    )
                } catch (e: Exception) {
                    // Log error but continue processing
                    println("Failed to send DataChunk: ${e.message}")
                }
            }
        }

        // Call user-provided handler
        onStartHandler(ctx)
    }

    override suspend fun onReady(ctx: ActrContext) {
        onReadyHandler(ctx)
    }

    override suspend fun onStop(ctx: ActrContext) {
        onStopHandler(ctx)
    }

    override suspend fun onError(
        ctx: ActrContext,
        event: ErrorEvent,
    ) {
        onErrorHandler(ctx, event)
    }

    /**
     * Dispatch an incoming RPC message.
     *
     * This method **must** be implemented by subclasses to handle incoming RPC requests from the
     * Shell (local application) side. Unlike the Rust version, there is no default forwarding
     * behavior - you must implement the logic.
     *
     * See [shell-actr-echo/client](https://github.com/Actrium/actrium/tree/main/examples) for a reference
     * implementation pattern.
     *
     * @param ctx Context for making RPC calls
     * @param envelope The incoming RPC envelope
     * @return Response bytes (protobuf encoded)
     * @throws IllegalStateException if dispatch is not implemented
     */
    override suspend fun dispatch(
        ctx: ActrContext,
        envelope: RpcEnvelope,
    ): ByteArray =
        throw IllegalStateException(
            "dispatch() must be implemented by subclass or use a custom Workload",
        )
}

/**
 * DSL builder for creating a workload.
 *
 * Example:
 * ```kotlin
 * val workload = workload {
 *     type = "acme/MyService@1.0.0"
 *
 *     onStart { ctx ->
 *         // Called when the workload starts
 *     }
 *
 *     onStop { ctx ->
 *         // Called when the workload stops
 *     }
 * }
 * ```
 */
inline fun workload(builder: WorkloadBuilder.() -> Unit): SimpleWorkload = WorkloadBuilder().apply(builder).build()

/** Builder for creating workloads. */
class WorkloadBuilder {
    private var _type: ActrType? = null
    private var startHandler: suspend (ActrContext) -> Unit = {}
    private var readyHandler: suspend (ActrContext) -> Unit = {}
    private var stopHandler: suspend (ActrContext) -> Unit = {}
    private var errorHandler: suspend (ActrContext, ErrorEvent) -> Unit = { _, _ -> }

    /** Set the actr type from a string. */
    var type: String
        get() = _type?.toTypeString() ?: ""
        set(value) {
            _type = value.toActrType()
        }

    /** Set the actr type directly. */
    fun type(actrType: ActrType) {
        _type = actrType
    }

    /** Set the actr type with publisher, name, and version. */
    fun type(
        publisher: String,
        name: String,
        version: String,
    ) {
        _type = ActrType(publisher = publisher, name = name, version = version)
    }

    /**
     * Set the onStart handler.
     *
     * @param handler Function called when the workload starts, receives the context
     */
    fun onStart(handler: suspend (ctx: ActrContext) -> Unit) {
        startHandler = handler
    }

    /**
     * Set the onReady handler.
     *
     * @param handler Function called when the node becomes ready, receives the context
     */
    fun onReady(handler: suspend (ctx: ActrContext) -> Unit) {
        readyHandler = handler
    }

    /**
     * Set the onStop handler.
     *
     * @param handler Function called when the workload stops, receives the context
     */
    fun onStop(handler: suspend (ctx: ActrContext) -> Unit) {
        stopHandler = handler
    }

    /**
     * Set the onError handler.
     *
     * @param handler Function called when the runtime reports a workload error
     */
    fun onError(handler: suspend (ctx: ActrContext, event: ErrorEvent) -> Unit) {
        errorHandler = handler
    }

    /**
     * Build the workload. Returns [SimpleWorkload] to allow setting target server ID before RPC
     * calls.
     */
    fun build(): SimpleWorkload {
        requireNotNull(_type) { "type must be set" }
        return SimpleWorkload(_type!!, startHandler, stopHandler, readyHandler, errorHandler)
    }
}

/**
 * Abstract base class for workloads with lifecycle hooks.
 *
 * Subclass this to create a workload with custom lifecycle handling. Before making RPC calls, you
 * must set the target server ID using [setTargetServerId].
 *
 * Example:
 * ```kotlin
 * class MyWorkload : RoutedWorkload("acme/MyService@1.0.0") {
 *     override suspend fun onStart(ctx: ActrContext) {
 *         // Custom start logic
 *     }
 *
 *     override suspend fun onStop(ctx: ActrContext) {
 *         // Custom stop logic
 *     }
 * }
 * ```
 */
abstract class RoutedWorkload(
    private val type: ActrType,
) : Workload {
    constructor(typeString: String) : this(typeString.toActrType())

    /**
     * The target server ID for RPC calls. Must be set before making RPC calls via
     * [setTargetServerId].
     */
    private val targetServerId = AtomicReference<ActrId?>(null)

    /**
     * Set the target server ID for RPC calls.
     *
     * This must be called after discovering the server and before making RPC calls.
     *
     * @param serverId The target server's ActrId
     */
    fun setTargetServerId(serverId: ActrId) {
        targetServerId.set(serverId)
    }

    /** Get the current target server ID, or null if not set. */
    fun getTargetServerId(): ActrId? = targetServerId.get()

    /** Called when the workload starts. Override to add custom logic. */
    override suspend fun onStart(ctx: ActrContext) {
        // Default: do nothing
    }

    /** Called when the workload is ready. Override to add custom logic. */
    override suspend fun onReady(ctx: ActrContext) {
        // Default: do nothing
    }

    /** Called when the workload stops. Override to add custom logic. */
    override suspend fun onStop(ctx: ActrContext) {
        // Default: do nothing
    }

    /** Called when the runtime reports a workload error. Override to add custom logic. */
    override suspend fun onError(
        ctx: ActrContext,
        event: ErrorEvent,
    ) {
        // Default: do nothing
    }

    /**
     * Dispatch an incoming RPC message. Override to implement message handling.
     *
     * This method **must** be overridden to handle incoming RPC requests. There is no default
     * forwarding behavior.
     *
     * @param ctx Context for making RPC calls
     * @param envelope The incoming RPC envelope
     * @return Response bytes (protobuf encoded)
     * @throws IllegalStateException if dispatch is not implemented
     */
    override suspend fun dispatch(
        ctx: ActrContext,
        envelope: RpcEnvelope,
    ): ByteArray = throw IllegalStateException("dispatch() must be overridden in subclass")
}
