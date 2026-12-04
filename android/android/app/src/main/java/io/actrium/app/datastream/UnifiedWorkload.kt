/**
 * Unified Workload for all services
 *
 * This Workload handles both local and remote service requests using the UnifiedDispatcher.
 * Local requests are routed to your UnifiedHandler implementation.
 * Remote requests are forwarded to discovered remote actrs.
 */
package io.actrium.app.datastream

import android.util.Log
import io.actrium.app.datastream.generated.UnifiedDispatcher
import io.actrium.app.datastream.generated.UnifiedHandler
import io.actrium.actr.ContextBridge
import io.actrium.actr.RpcEnvelopeBridge
import io.actrium.actr.dsl.ErrorEvent
import io.actrium.actr.dsl.Workload

/**
 * Unified Workload
 *
 * Usage:
 * ```kotlin
 * val handler = MyUnifiedHandler()
 * val workload = dynamicWorkload(lifecycle = UnifiedWorkload(handler))
 * val node = ActrNode.linked(configPath, actrType, workload)
 * val actrRef = node.start()
 *
 * // Wait for remote service discovery
 * delay(2000)
 *
 * // Make local or remote RPC calls
 * val response = actrRef.call("route.key", PayloadType.RPC_RELIABLE, payload, 30000L)
 * ```
 */
class UnifiedWorkload(
    private val handler: UnifiedHandler
) : Workload {

    companion object {
        private const val TAG = "UnifiedWorkload"
    }

    override suspend fun onStart(ctx: ContextBridge) {
        Log.i(TAG, "UnifiedWorkload.onStart")
        // Discover all remote services
        Log.i(TAG, "📡 Discovering remote services...")
        UnifiedDispatcher.discoverRemoteServices(ctx)
        Log.i(TAG, "✅ Remote services discovered")
    }

    override suspend fun onReady(ctx: ContextBridge) = Unit

    override suspend fun onError(ctx: ContextBridge, event: ErrorEvent) = Unit

    override suspend fun onStop(ctx: ContextBridge) {
        Log.i(TAG, "UnifiedWorkload.onStop")
    }

    /**
     * Dispatch RPC requests
     *
     * Uses the UnifiedDispatcher to route requests to:
     * - Local handler methods for local service routes
     * - Remote actrs for remote service routes
     */
    override suspend fun dispatch(ctx: ContextBridge, envelope: RpcEnvelopeBridge): ByteArray {
        Log.i(TAG, "🔀 dispatch() called")
        Log.i(TAG, "   route_key: ${envelope.routeKey}")
        Log.i(TAG, "   request_id: ${envelope.requestId}")
        Log.i(TAG, "   payload size: ${envelope.payload.size} bytes")

        return UnifiedDispatcher.dispatch(handler, ctx, envelope)
    }
}
