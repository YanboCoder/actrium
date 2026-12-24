package io.actrium.app.home

import android.content.Context
import android.util.Base64
import io.actrium.actr.ActrId
import io.actrium.actr.ActrNode
import io.actrium.actr.ActrRefWrapper
import io.actrium.actr.ActrType
import io.actrium.actr.DataChunk
import io.actrium.actr.PayloadType
import io.actrium.actr.RtcPeerStateListener
import io.actrium.actr.RtcPeerStateSubscription
import io.actrium.actr.ServiceEventBridge
import io.actrium.actr.ServiceEventListener
import io.actrium.actr.ServiceReplyStreamCallback
import io.actrium.actr.VerifierResponse
import io.actrium.actr.WebRtcPeerStateBridge
import io.actrium.actr.dsl.RealmIdentityStore
import io.actrium.app.core.log.AppLog
import io.actrium.app.renderer.KeelCapabilityRequest
import io.actrium.app.renderer.KeelCapabilityResult
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean

/** Owns authenticated Front actors, event subscriptions, reply streams, and uploads per tab. */
class RealmServiceInvoker(
    context: Context,
    private val frontRevisions: FrontRevisionRegistry,
    private val isRevisionLive: (tabId: String, frontRevision: String) -> Boolean,
    private val eventSink: (tabId: String, eventName: String, payloadJson: String) -> Unit,
    private val onReconnect: (tabId: String) -> Unit = {},
) : KeelCapabilityBroker.ServiceInvoker {
    private val appContext = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val runtimes = ConcurrentHashMap<String, Runtime>()
    private val runtimeLocks = ConcurrentHashMap<String, Mutex>()
    private val eventSubscriptions = ConcurrentHashMap<String, EventSubscription>()
    private val replyStreams = ConcurrentHashMap<String, ReplyStream>()
    private val uploads = ConcurrentHashMap<String, Upload>()
    private val runtimeGenerations = ConcurrentHashMap<String, Long>()
    private val topologies = RealmTabTopologies()
    private val closed = AtomicBoolean(false)

    override fun invoke(
        request: KeelCapabilityRequest,
        route: String,
        operation: String,
        payloadBase64: String,
        timeoutMs: Long,
        uploadId: String?,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            val response = try {
                awaitRequestRevisionActive(request)
                val requestGeneration = runtimeGenerations[request.tabId] ?: 0L
                val payload = Base64.decode(payloadBase64, Base64.DEFAULT)
                require(payload.size <= MAX_RPC_PAYLOAD_BYTES) { "The Service payload exceeds 1 MiB" }
                when (operation) {
                    "continue" -> {
                        val id = uploadId ?: error("The Service upload ID is missing")
                        val upload = activeUpload(request.tabId, id)
                        // A continued upload legitimately moves on to a different
                        // declared route: Guests open with BeginUpload, then
                        // continue on FinishUpload or CancelStream. Only the
                        // Front's declared routes are in scope here, matching
                        // macOS RealmServiceBinding.callUpload.
                        require(route in upload.runtime.routes) {
                            "The Service route is not declared by this Front"
                        }
                        callResult(upload.runtime.reference.callPeer(upload.runtime.target, route, payload, timeoutMs))
                    }
                    "call", "open" -> {
                        val runtime = runtimeFor(request, requestGeneration)
                        require(route in runtime.routes) { "The Service route is not declared by this Front" }
                        if (operation == "call") {
                            callResult(runtime.reference.callPeer(runtime.target, route, payload, timeoutMs))
                        } else {
                            val id = UUID.randomUUID().toString()
                            val key = uploadKey(request.tabId, id)
                            val upload = Upload(request.tabId, runtime, System.currentTimeMillis())
                            synchronized(uploads) {
                                require(uploads.values.count { it.tabId == request.tabId } < MAX_UPLOADS_PER_TAB) {
                                    "Too many active Service uploads"
                                }
                                uploads[key] = upload
                            }
                            try {
                                val bytes = runtime.reference.callPeer(runtime.target, route, payload, timeoutMs)
                                check(uploads[key] === upload && isCurrent(request.tabId, runtime)) {
                                    "The Service upload is unavailable"
                                }
                                callResult(bytes, id)
                            } catch (e: Exception) {
                                uploads.remove(key, upload)
                                throw e
                            }
                        }
                    }
                    else -> error("Unsupported Service upload operation")
                }
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                AppLog.e(TAG, e) { "Realm Service call failed for ${request.tabId}" }
                JSONObject()
                    .put("success", false)
                    .put("message", e.message ?: "Service call failed")
                    .toString()
            }
            completion(KeelCapabilityResult.success(response))
        }
    }

    override fun subscribeEvents(
        request: KeelCapabilityRequest,
        events: List<String>,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            try {
                awaitRequestRevisionActive(request)
                val requestGeneration = runtimeGenerations[request.tabId] ?: 0L
                require(events.isNotEmpty() && events.size == events.toSet().size) {
                    "The Service event subscription is empty or contains duplicates"
                }
                val runtime = runtimeFor(request, requestGeneration)
                require(runtime.events.containsAll(events)) {
                    "The Service event subscription is outside this Front's declarations"
                }
                val id = UUID.randomUUID().toString()
                eventSubscriptions[id] = EventSubscription(id, request.tabId, runtime, events.toSet())
                try {
                    runtime.reference.setServiceEventPeer(runtime.target)
                    check(isCurrent(request.tabId, runtime)) { "The guest tab closed" }
                    completion(KeelCapabilityResult.success(JSONObject().put("subscriptionId", id).toString()))
                } catch (e: Exception) {
                    eventSubscriptions.remove(id)
                    if (eventSubscriptions.values.none {
                        it.tabId == request.tabId && it.runtime.id == runtime.id
                    }) {
                        runCatching { runtime.reference.setServiceEventPeer(null) }
                    }
                    throw e
                }
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                completion(KeelCapabilityResult.failure(e.message ?: "Could not subscribe to Service events"))
            }
        }
    }

    override fun unsubscribeEvents(
        request: KeelCapabilityRequest,
        subscriptionId: String,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            try {
                awaitRequestRevisionActive(request)
                val subscription = eventSubscriptions[subscriptionId]
                require(subscription != null && subscription.tabId == request.tabId) {
                    "The Service event subscription is unavailable"
                }
                eventSubscriptions.remove(subscriptionId)
                if (eventSubscriptions.values.none {
                    it.tabId == request.tabId && it.runtime.id == subscription.runtime.id
                }) {
                    subscription.runtime.reference.setServiceEventPeer(null)
                }
                completion(KeelCapabilityResult.success())
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                completion(KeelCapabilityResult.failure(e.message ?: "Could not unsubscribe from Service events"))
            }
        }
    }

    override fun registerStream(
        request: KeelCapabilityRequest,
        streamId: String,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            try {
                awaitRequestRevisionActive(request)
                val requestGeneration = runtimeGenerations[request.tabId] ?: 0L
                require(STREAM_ID.matches(streamId)) { "The Service DataStream ID is invalid" }
                val runtime = runtimeFor(request, requestGeneration)
                val id = UUID.randomUUID().toString()
                val registration = ReplyStream(id, request.tabId, runtime, streamId)
                synchronized(replyStreams) {
                    require(replyStreams.values.none { it.tabId == request.tabId && it.streamId == streamId }) {
                        "The Service DataStream is already registered"
                    }
                    require(replyStreams.values.count { it.tabId == request.tabId } < MAX_STREAMS_PER_TAB) {
                        "Too many active Service DataStreams"
                    }
                    check(isCurrent(request.tabId, runtime)) { "The guest tab closed" }
                    replyStreams[id] = registration
                }
                val callback = object : ServiceReplyStreamCallback {
                    override suspend fun onStream(chunk: DataChunk, sender: ActrId) {
                        if (sender != runtime.target) return
                        val current = replyStreams[id] ?: return
                        if (current.runtime.id != runtime.id) return
                        if (chunk.streamId != streamId || chunk.payload.size > MAX_FILE_BYTES) {
                            failStream(current, "The Service reply contained an invalid chunk.", "realm_service_stream_invalid_chunk")
                            return
                        }
                        emit(
                            request.tabId,
                            JSONObject()
                                .put("tabId", request.tabId)
                                .put("subscriptionId", id)
                                .put("streamId", streamId)
                                .put("sequence", chunk.sequence.toString())
                                .put("payloadBase64", Base64.encodeToString(chunk.payload, Base64.NO_WRAP)),
                        )
                    }

                    override suspend fun onHistoryFull() {
                        replyStreams[id]?.let {
                            failStream(
                                it,
                                "The Service reply exceeded its replay-history budget.",
                                "realm_service_stream_sequence_history_full",
                            )
                        }
                    }
                }
                try {
                    runtime.reference.registerServiceStream(streamId, runtime.target, callback)
                    check(isCurrent(request.tabId, runtime) && replyStreams[id] === registration) {
                        "The guest tab closed"
                    }
                    completion(KeelCapabilityResult.success(JSONObject().put("subscriptionId", id).toString()))
                } catch (e: Exception) {
                    replyStreams.remove(id)
                    runCatching { runtime.reference.unregisterServiceStream(streamId) }
                    throw e
                }
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                completion(KeelCapabilityResult.failure(e.message ?: "Could not register the Service DataStream"))
            }
        }
    }

    override fun unregisterStream(
        request: KeelCapabilityRequest,
        streamId: String,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            try {
                awaitRequestRevisionActive(request)
                val registrations = replyStreams.values.filter {
                    it.tabId == request.tabId && it.streamId == streamId
                }
                registrations.forEach { removeReplyStream(it) }
                completion(KeelCapabilityResult.success())
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                completion(KeelCapabilityResult.failure(e.message ?: "Could not unregister the Service DataStream"))
            }
        }
    }

    override fun sendUpload(
        request: KeelCapabilityRequest,
        uploadId: String,
        streamId: String,
        chunkSize: Int,
        payloadBase64: String?,
        fileSource: KeelCapabilityBroker.FileImporter.UploadSource?,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            try {
                awaitRequestRevisionActive(request)
                require(STREAM_ID.matches(streamId)) { "The Service DataStream ID is invalid" }
                require(chunkSize in 1..65_535) { "The Service upload chunk size is invalid" }
                require((payloadBase64 != null) xor (fileSource != null)) {
                    "The Service upload accepts one file source"
                }
                val payload = payloadBase64?.let { Base64.decode(it, Base64.DEFAULT) }
                if (payload != null) require(payload.size <= MAX_FILE_BYTES) { "The Service upload exceeds 7 MiB" }
                val upload = activeUpload(request.tabId, uploadId)
                try {
                    withTimeout(UPLOAD_SEND_TIMEOUT_MS) {
                        // macOS RealmServiceUploadChunks numbers DataChunks 1-based;
                        // the receiving stream protocol expects that convention.
                        var sequence = 0UL
                        var offset = 0L
                        val size = fileSource?.size ?: payload!!.size.toLong()
                        while (offset < size) {
                            val end = minOf(offset + chunkSize, size)
                            sequence += 1UL
                            val chunkPayload = if (fileSource != null) {
                                fileSource.read(offset, (end - offset).toInt())
                            } else {
                                payload!!.copyOfRange(offset.toInt(), end.toInt())
                            }
                            val chunk = DataChunk(
                                streamId = streamId,
                                sequence = sequence,
                                payload = chunkPayload,
                                metadata = emptyList(),
                                timestampMs = System.currentTimeMillis(),
                            )
                            upload.runtime.reference.sendDataChunk(
                                upload.runtime.target,
                                chunk,
                                PayloadType.STREAM_RELIABLE,
                            )
                            offset = end
                        }
                    }
                } finally {
                    fileSource?.close()
                }
                completion(KeelCapabilityResult.success())
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                completion(KeelCapabilityResult.failure(e.message ?: "Could not send the Service upload"))
            }
        }
    }

    override fun closeUpload(
        request: KeelCapabilityRequest,
        uploadId: String,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            try {
                awaitRequestRevisionActive(request)
                activeUpload(request.tabId, uploadId)
                // Guests already settled the upload through FinishUpload or
                // CancelStream; macOS RealmServiceBinding.closeUpload only
                // releases the pin, so no extra RPC goes to the Service.
                uploads.remove(uploadKey(request.tabId, uploadId))
                completion(KeelCapabilityResult.success())
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                completion(KeelCapabilityResult.failure(e.message ?: "Could not close the Service upload"))
            }
        }
    }

    fun closeTabs(tabIds: Set<String>) {
        val ids = tabIds.toSet()
        if (ids.isEmpty()) return
        topologies.clear(ids)
        val generations = ids.associateWith { tabId ->
            runtimeGenerations.merge(tabId, 1L) { current, _ -> current + 1L } ?: 1L
        }
        eventSubscriptions.entries.removeIf { it.value.tabId in ids }
        val retiredStreams = replyStreams.values.filter { it.tabId in ids }
        replyStreams.entries.removeIf { it.value.tabId in ids }
        uploads.entries.removeIf { it.value.tabId in ids }
        if (closed.get()) return
        scope.launch {
            retiredStreams.forEach { removeReplyStream(it) }
            ids.forEach { tabId ->
                val generation = generations.getValue(tabId)
                val lock = runtimeLocks[tabId] ?: return@forEach
                lock.withLock {
                    if (runtimeGenerations[tabId] == generation) {
                        runtimes[tabId]?.takeIf { it.generation < generation }?.let { runtime ->
                            runtimes.remove(tabId, runtime)
                            runtime.shutdown()
                        }
                    }
                }
            }
        }
    }

    fun close() {
        if (!closed.compareAndSet(false, true)) return
        eventSubscriptions.clear()
        runtimeGenerations.clear()
        topologies.close()
        val retiredStreams = replyStreams.values.toList()
        replyStreams.clear()
        uploads.clear()
        val tabIds = (runtimes.keys + runtimeLocks.keys).toSet()
        scope.launch {
            retiredStreams.forEach { removeReplyStream(it) }
            tabIds.forEach { tabId ->
                val lock = runtimeLocks[tabId]
                if (lock != null) {
                    lock.withLock {
                        runtimes.remove(tabId)?.shutdown()
                    }
                } else {
                    runtimes.remove(tabId)?.shutdown()
                }
            }
            runtimeLocks.clear()
            scope.cancel()
        }
    }

    private fun isCurrent(tabId: String, runtime: Runtime): Boolean =
        !closed.get() && runtimes[tabId] === runtime &&
            (runtimeGenerations[tabId] ?: 0L) == runtime.generation

    private fun emit(tabId: String, payload: JSONObject) {
        eventSink(tabId, "realmServiceEvent", payload.toString())
    }

    private fun deliverEvent(runtimeId: String, tabId: String, event: ServiceEventBridge) {
        if (event.payload.size > MAX_RPC_PAYLOAD_BYTES) return
        val recipients = eventSubscriptions.values.filter {
            it.tabId == tabId && it.runtime.id == runtimeId && event.event in it.events
        }
        recipients.forEach { subscription ->
            emit(
                tabId,
                JSONObject()
                    .put("tabId", tabId)
                    .put("subscriptionId", subscription.id)
                    .put("event", event.event)
                    .put("payloadBase64", Base64.encodeToString(event.payload, Base64.NO_WRAP)),
            )
        }
    }

    private fun failStream(stream: ReplyStream, message: String, code: String) {
        if (replyStreams.remove(stream.id, stream)) {
            emit(
                stream.tabId,
                JSONObject()
                    .put("tabId", stream.tabId)
                    .put("subscriptionId", stream.id)
                    .put("streamId", stream.streamId)
                    .put("sequence", "0")
                    .put("payloadBase64", "")
                    .put("error", message)
                    .put("errorCode", code),
            )
            scope.launch { removeReplyStream(stream) }
        }
    }

    private suspend fun removeReplyStream(stream: ReplyStream) {
        replyStreams.remove(stream.id, stream)
        runCatching { stream.runtime.reference.unregisterServiceStream(stream.streamId) }
            .onFailure { AppLog.e(TAG, it) { "Could not unregister Service DataStream ${stream.streamId}" } }
    }

    private fun activeUpload(tabId: String, uploadId: String): Upload {
        require(UUID_REGEX.matches(uploadId)) { "The Service upload ID is invalid" }
        val key = uploadKey(tabId, uploadId)
        val upload = uploads[key] ?: error("The Service upload is unavailable")
        if (System.currentTimeMillis() - upload.createdAtMs > UPLOAD_LIFETIME_MS) {
            uploads.remove(key, upload)
            error("The Service upload has expired")
        }
        return upload
    }

    private fun uploadKey(tabId: String, uploadId: String) = "$tabId|$uploadId"

    private fun callResult(bytes: ByteArray, uploadId: String? = null): String = JSONObject()
        .put("success", true)
        .put("payloadBase64", Base64.encodeToString(bytes, Base64.NO_WRAP))
        .apply { uploadId?.let { put("uploadId", it) } }
        .toString()

    // Public entry points capture requestGeneration before launching their
    // coroutine, while frontRevision travels with the request from the Guest
    // root that issued it. Both are checked again after authorization and
    // around runtime creation so a queued request cannot adopt a later Front.
    private suspend fun runtimeFor(request: KeelCapabilityRequest, requestGeneration: Long): Runtime {
        if (closed.get()) error("The browser closed")
        checkRequestCurrent(request, requestGeneration)
        runtimes[request.tabId]?.takeIf { it.generation == requestGeneration }?.let { return it }
        val lock = runtimeLocks.getOrPut(request.tabId) { Mutex() }
        return lock.withLock {
            if (closed.get()) error("The browser closed")
            checkRequestCurrent(request, requestGeneration)
            runtimes[request.tabId]?.let { existing ->
                if (existing.generation == requestGeneration) return@withLock existing
                runtimes.remove(request.tabId, existing)
                existing.shutdown()
            }
            val opened = openRuntime(
                tabId = request.tabId,
                frontRevision = request.frontRevision,
                profileJson = request.profileJson
                    ?: error("The verified Realm metadata is unavailable"),
                packageBytes = request.packageBytes
                    ?: error("The verified Front archive is unavailable"),
                generation = requestGeneration,
            )
            if (closed.get() || !isRequestCurrent(request, requestGeneration)) {
                opened.shutdown()
                error("The Front changed while the Service runtime was opening")
            }
            runtimes[request.tabId] = opened
            opened
        }
    }

    /**
     * The live Front/Service endpoints `about:actr-discovery` inspects, plus the
     * Verifier entry points. Reuses the tab's Service runtime when the Guest
     * already opened one for this Front revision, otherwise opens it from the
     * verified package the tab holds (macOS `readyConnection`).
     */
    suspend fun discoveryEndpoint(
        tabId: String,
        frontRevision: String,
        profileJson: String,
        packageBytes: ByteArray,
    ): DiscoveryEndpoint {
        if (closed.get()) error("The browser closed")
        check(frontRevisions.isCurrent(tabId, frontRevision)) { "The Front is no longer active" }
        val generation = runtimeGenerations[tabId] ?: 0L
        val runtime = runtimes[tabId]?.takeIf { it.generation == generation }
            ?: openDiscoveryRuntime(tabId, frontRevision, profileJson, packageBytes, generation)
        check(frontRevisions.isCurrent(tabId, frontRevision)) {
            "The Front changed while the Service runtime was opening"
        }
        return DiscoveryEndpoint(
            frontId = renderActrId(runtime.reference.actrId()),
            serviceId = renderActrId(runtime.target),
            kind = "rpc",
            generation = runtime.generation,
            discoverProfileCandidates = { type ->
                runtime.reference.discoverProfileCandidates(actrType(type), DISCOVERY_CANDIDATE_LIMIT)
            },
            discoverProfileBinding = { type ->
                runtime.reference.discoverProfileBinding(runtime.target, actrType(type))
            },
            applicationAssurance = { frontId, serviceId, dependencyIds ->
                runtime.reference.getApplicationAssurance(frontId, serviceId, dependencyIds)
            },
            profileAssuranceDetail = { frontId, serviceId, actrId, digest ->
                runtime.reference.getProfileAssuranceDetail(frontId, serviceId, actrId, digest)
            },
        )
    }

    /** The tab's topology, shared by the badge, Discovery and its runtime. */
    internal fun topology(tabId: String, frontRevision: String, profileJson: String): RealmTabTopology? =
        topologies.topology(tabId, frontRevision, profileJson)

    /**
     * Applies a Front's `host:tab.setActiveTopology` selection once its staged
     * revision is active. The Host publishes a committed candidate before the
     * registry activates it, and activation clears the tab topology; applying
     * earlier would let that cleanup erase the startup selection.
     */
    internal suspend fun selectTopology(
        request: KeelCapabilityRequest,
        edges: List<Pair<String, String>>,
    ): List<Pair<String, String>> {
        awaitRequestRevisionActive(request)
        val profileJson = request.profileJson
            ?: error("The verified Realm metadata is unavailable")
        check(isRequestRevisionCurrent(request)) {
            "The Front changed before the topology was applied"
        }
        val active = topologies.select(request.tabId, request.frontRevision, profileJson, edges)
        check(isRequestRevisionCurrent(request)) {
            "The Front changed while the topology was applied"
        }
        return active
    }

    /** The active edges of [tabId] at [frontRevision], or null before it exists. */
    internal fun activeEdges(tabId: String, frontRevision: String): List<Pair<String, String>>? =
        topologies.activeEdges(tabId, frontRevision)

    /**
     * Rejects a Verifier response whose runtime was replaced while the query
     * was in flight (macOS `badgeAssurance` / Windows `BadgeAsync`).
     */
    internal fun confirmDiscoveryEndpoint(
        tabId: String,
        frontRevision: String,
        endpoint: DiscoveryEndpoint,
    ) {
        check(frontRevisions.isCurrent(tabId, frontRevision)) {
            "The Front changed while the Verifier replied"
        }
        val generation = runtimeGenerations[tabId] ?: 0L
        val runtime = runtimes[tabId]?.takeIf { it.generation == generation }
            ?: error("The Service connection changed while the Verifier replied")
        check(
            runtime.generation == endpoint.generation &&
                renderActrId(runtime.reference.actrId()) == endpoint.frontId &&
                renderActrId(runtime.target) == endpoint.serviceId,
        ) {
            "The Service connection changed while the Verifier replied"
        }
    }

    private suspend fun openDiscoveryRuntime(
        tabId: String,
        frontRevision: String,
        profileJson: String,
        packageBytes: ByteArray,
        generation: Long,
    ): Runtime {
        val lock = runtimeLocks.getOrPut(tabId) { Mutex() }
        return lock.withLock {
            if (closed.get()) error("The browser closed")
            runtimes[tabId]?.let { existing ->
                if (existing.generation == generation) return@withLock existing
                runtimes.remove(tabId, existing)
                existing.shutdown()
            }
            val opened = openRuntime(tabId, frontRevision, profileJson, packageBytes, generation)
            if (closed.get() || (runtimeGenerations[tabId] ?: 0L) != generation ||
                !frontRevisions.isCurrent(tabId, frontRevision)
            ) {
                opened.shutdown()
                error("The Front changed while the Service runtime was opening")
            }
            runtimes[tabId] = opened
            opened
        }
    }

    /** The verified endpoints and Verifier calls for one running Front. */
    class DiscoveryEndpoint(
        val frontId: String,
        val serviceId: String,
        val kind: String,
        /** Runtime generation the endpoint was opened at. */
        val generation: Long,
        val discoverProfileCandidates: suspend (actrType: String) -> List<ActrId>,
        /** Managed binding lookup for indirect App Profile types. */
        val discoverProfileBinding: suspend (actrType: String) -> List<ActrId>,
        val applicationAssurance: suspend (
            frontId: String,
            serviceId: String?,
            dependencyIds: List<String>,
        ) -> VerifierResponse,
        val profileAssuranceDetail: suspend (
            frontId: String,
            serviceId: String,
            actrId: String,
            expectedStateDigestHex: String,
        ) -> VerifierResponse,
    )

    private fun checkRequestCurrent(request: KeelCapabilityRequest, requestGeneration: Long) {
        check(isRequestCurrent(request, requestGeneration)) {
            "The Front changed before the Service request was dispatched"
        }
    }

    /** A committed candidate starts its Guest before the Host activates its
     *  revision, so startup Service requests can arrive while publication is
     *  still queued. Wait for the registry to activate the revision; fail fast
     *  when the attachment is discarded ([isRevisionLive] turns false) or the
     *  bounded activation deadline passes. */
    private suspend fun awaitRequestRevisionActive(request: KeelCapabilityRequest) {
        if (isRequestRevisionCurrent(request)) return
        val deadline = System.currentTimeMillis() + ACTIVATION_WAIT_TIMEOUT_MS
        while (true) {
            if (!isRevisionLive(request.tabId, request.frontRevision)) {
                error("The attachment was discarded before the Front activated")
            }
            if (isRequestRevisionCurrent(request)) return
            if (System.currentTimeMillis() >= deadline) {
                error("The Front did not activate before the Service deadline")
            }
            delay(ACTIVATION_POLL_INTERVAL_MS)
        }
    }

    private fun isRequestCurrent(request: KeelCapabilityRequest, requestGeneration: Long): Boolean =
        isRequestGenerationCurrent(request.tabId, requestGeneration) && isRequestRevisionCurrent(request)

    private fun isRequestRevisionCurrent(request: KeelCapabilityRequest): Boolean =
        frontRevisions.isCurrent(request.tabId, request.frontRevision)

    private fun isRequestGenerationCurrent(tabId: String, requestGeneration: Long): Boolean =
        (runtimeGenerations[tabId] ?: 0L) == requestGeneration

    private suspend fun openRuntime(
        tabId: String,
        frontRevision: String,
        profileJson: String,
        packageBytes: ByteArray,
        generation: Long,
    ): Runtime {
        val profile = JSONObject(profileJson)
        val archive = packageBytes
        val connection = Connection(profile)
        val serviceType = actrType(profile.getString("serviceType"))
        val capabilities = JSONObject(profile.getString("capabilities"))
        val serviceCapabilities = capabilities.getJSONObject("hostModules")
            .optJSONObject("service") ?: capabilities.getJSONObject("hostModules").getJSONObject("host:service")
        val routes = serviceCapabilities.optJSONArray("rpc").stringSet()
        val events = serviceCapabilities.optJSONArray("events").stringSet()
        val topology = topologies.topology(tabId, frontRevision, profileJson)
        val directory = File(appContext.filesDir, "realm-front-${UUID.randomUUID()}")
        if (!directory.mkdirs()) error("Could not create the Front runtime directory")
        val config = File(directory, "actr.toml")
        config.writeText(runtimeConfiguration(directory, connection, serviceType, profile))
        val membership = RealmIdentityStore(appContext).membership(
            realm = connection.realm,
            providerId = connection.providerId,
            issuer = connection.issuerUrl,
        )
        val runtimeId = UUID.randomUUID().toString()
        val listener = object : ServiceEventListener {
            override fun onEvent(event: ServiceEventBridge) {
                deliverEvent(runtimeId, tabId, event)
            }
        }
        var node: ActrNode? = null
        var reference: ActrRefWrapper? = null
        try {
            val openedNode = ActrNode.newFromFrontWithMembershipAndEvents(
                configPath = config.path,
                frontArchive = archive,
                serviceType = serviceType,
                membership = membership,
                events = events.sorted(),
                listener = listener,
            )
            node = openedNode
            val openedReference = openedNode.start()
            reference = openedReference
            topology?.bind(openedReference)
            var lastError: Exception? = null
            val deadline = System.currentTimeMillis() + DISCOVERY_TIMEOUT_MS
            while (System.currentTimeMillis() < deadline) {
                try {
                    val target = openedReference.discoverService(serviceType)
                    openedReference.preparePeerRpc(target, PEER_PREPARATION_TIMEOUT_MS)
                    val peerSubscription = try {
                        openedReference.subscribeRtcPeerStatus(
                            target,
                            ReconnectListener { onReconnect(tabId) },
                        )
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        AppLog.w(TAG, e) { "Could not watch the Service peer state for $tabId" }
                        null
                    }
                    return Runtime(
                        runtimeId,
                        generation,
                        openedNode,
                        openedReference,
                        target,
                        routes,
                        events,
                        directory,
                        peerSubscription,
                    )
                } catch (e: Exception) {
                    if (e is CancellationException) throw e
                    lastError = e
                    delay(DISCOVERY_RETRY_MS)
                }
            }
            throw lastError ?: IllegalStateException("The Realm Service is not online")
        } catch (e: Exception) {
            runCatching { reference?.shutdown() }
                .onFailure { AppLog.e(TAG, it) { "Could not shut down a failed Service runtime" } }
            runCatching { reference?.waitForShutdown() }
                .onFailure { AppLog.e(TAG, it) { "Could not await a failed Service runtime shutdown" } }
            runCatching { node?.close() }
                .onFailure { AppLog.e(TAG, it) { "Could not close a failed Service runtime node" } }
            runCatching { directory.deleteRecursively() }
                .onFailure { AppLog.e(TAG, it) { "Could not remove a failed Service runtime directory" } }
            throw e
        }
    }

    private fun runtimeConfiguration(
        directory: File,
        connection: Connection,
        serviceType: ActrType,
        profile: JSONObject,
    ): String = runtimeConfig(
        signalingUrl = connection.signalingUrl,
        issuerUrl = connection.issuerUrl,
        realm = connection.realm,
        dataDir = directory.path,
        serviceType = "${serviceType.publisher}/${serviceType.name}@${serviceType.version}",
        stunUrls = connection.stunUrls,
        turnUrls = connection.turnUrls,
        trustedKeyBase64 = profile.getString("trustedFrontKeyBase64"),
        verifier = verifierConfig(profile),
    )

    private fun actrType(value: String): ActrType {
        val publisher = value.substringBefore('/')
        val name = value.substringAfter('/').substringBefore('@')
        val version = value.substringAfter('@')
        require(publisher.isNotEmpty() && name.isNotEmpty() && version.isNotEmpty()) {
            "The verified Service actr type is invalid"
        }
        return ActrType(publisher, name, version)
    }

    /** `<serial hex>.<realm>`, matching the macOS renderActrId. */
    private fun renderActrId(id: ActrId): String = "${id.serialNumber.toString(16)}.${id.realm}"

    private class Connection(profile: JSONObject) {
        val realm = profile.getString("realmName")
        val providerId = profile.getString("providerId")
        val issuerUrl = profile.getString("issuerUrl")
        val signalingUrl: String
        val stunUrls: List<String>
        val turnUrls: List<String>

        init {
            val provider = JSONObject(profile.getString("verifiedProfileBody")).getJSONObject("provider")
            val signaling = provider.getJSONArray("signaling")
            val endpoints = (0 until signaling.length()).map { signaling.getJSONObject(it) }
                .sortedBy { it.optInt("priority") }
            signalingUrl = endpoints.firstOrNull()?.getString("url") ?: ""
            require(signalingUrl.startsWith("wss://")) { "The verified signaling endpoint is invalid" }
            val ice = provider.optJSONArray("ice")
            val urls = buildList {
                if (ice != null) {
                    for (group in 0 until ice.length()) {
                        val values = ice.getJSONObject(group).optJSONArray("urls") ?: continue
                        for (index in 0 until values.length()) add(values.getString(index))
                    }
                }
            }
            stunUrls = urls.filter { it.startsWith("stun:") || it.startsWith("stuns:") }
            turnUrls = urls.filter { it.startsWith("turn:") || it.startsWith("turns:") }
        }
    }

    private class Runtime(
        val id: String,
        val generation: Long,
        private val node: ActrNode,
        val reference: ActrRefWrapper,
        val target: ActrId,
        val routes: Set<String>,
        val events: Set<String>,
        private val directory: File,
        private val peerSubscription: RtcPeerStateSubscription?,
    ) {
        private val closed = AtomicBoolean(false)

        suspend fun shutdown() {
            if (!closed.compareAndSet(false, true)) return
            runCatching { peerSubscription?.close() }
            runCatching { reference.setServiceEventPeer(null) }
            runCatching { reference.shutdown() }
            runCatching { reference.waitForShutdown() }
            node.close()
            directory.deleteRecursively()
        }
    }

    /** Invalidates a badge round when the Service peer recovers or rebuilds. */
    private class ReconnectListener(private val onReconnect: () -> Unit) : RtcPeerStateListener {
        private var previous: WebRtcPeerStateBridge? = null

        override suspend fun onState(state: WebRtcPeerStateBridge) {
            val last = previous
            previous = state
            // Ignore the initial replay and changes to ICE path statistics.
            if (last != null && state.sendable &&
                (!last.sendable || state.pcGeneration != last.pcGeneration)
            ) {
                onReconnect()
            }
        }
    }

    private data class EventSubscription(
        val id: String,
        val tabId: String,
        val runtime: Runtime,
        val events: Set<String>,
    )

    private data class ReplyStream(
        val id: String,
        val tabId: String,
        val runtime: Runtime,
        val streamId: String,
    )

    private data class Upload(
        val tabId: String,
        val runtime: Runtime,
        val createdAtMs: Long,
    )

    companion object {
        private const val TAG = "RealmServiceInvoker"
        private const val MAX_RPC_PAYLOAD_BYTES = 1024 * 1024
        private const val MAX_FILE_BYTES = 7 * 1024 * 1024
        private const val MAX_UPLOADS_PER_TAB = 8
        private const val MAX_STREAMS_PER_TAB = 8
        private const val DISCOVERY_TIMEOUT_MS = 30_000L
        private const val DISCOVERY_RETRY_MS = 500L
        // Signaling caps route candidates at this size on every platform.
        private const val DISCOVERY_CANDIDATE_LIMIT = 64u
        // The Host publishes within its commit (20s) and adoption-final
        // (25s) bounds; this backstop only fires on a wedged Host main thread.
        private const val ACTIVATION_WAIT_TIMEOUT_MS = 35_000L
        private const val ACTIVATION_POLL_INTERVAL_MS = 25L
        private const val PEER_PREPARATION_TIMEOUT_MS = 5_000L
        private const val UPLOAD_SEND_TIMEOUT_MS = 120_000L
        private const val UPLOAD_LIFETIME_MS = 300_000L
        private val STREAM_ID = Regex("[A-Za-z0-9_-]{1,128}")
        private val UUID_REGEX = Regex("[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}")
    }
}

private fun JSONArray?.stringSet(): Set<String> {
    if (this == null) return emptySet()
    return (0 until length()).map { getString(it) }.toSet()
}

/**
 * TOML basic-string quoting. [JSONObject.quote] must not be used here:
 * it emits JSON escapes such as "\/" for forward slashes, which are
 * invalid TOML and make the runtime config unparseable.
 */
private fun tomlLiteral(value: String): String {
    val out = StringBuilder(value.length + 2)
    out.append('"')
    for (c in value) {
        when (c) {
            '\\' -> out.append("\\\\")
            '"' -> out.append("\\\"")
            '\b' -> out.append("\\b")
            '\t' -> out.append("\\t")
            '\n' -> out.append("\\n")
            '\u000C' -> out.append("\\f")
            '\r' -> out.append("\\r")
            else -> if (c < ' ' || c == '\u007F') {
                out.append(String.format("\\u%04X", c.code))
            } else {
                out.append(c)
            }
        }
    }
    out.append('"')
    return out.toString()
}

/** The Verifier the core accepted with the App Profile. */
internal data class VerifierConfig(
    val url: String,
    val publicKey: String,
    val policyDigest: String,
    val profileSequence: ULong,
    val allowUnboundStreams: Boolean,
)

/**
 * Reads the Verifier copied from the core-accepted `AppProfileInfo` into the
 * profile JSON. An incomplete object throws: starting the runtime without a
 * Verifier would silently turn every assurance query into
 * `VERIFIER_NOT_CONFIGURED`.
 */
internal fun verifierConfig(profile: JSONObject): VerifierConfig? {
    val verifier = profile.optJSONObject("verifier") ?: return null
    val sequence = profile.getString("profileSequence").toULongOrNull()
        ?: throw IllegalArgumentException("profileSequence is not an unsigned integer")
    return VerifierConfig(
        url = verifier.getString("url"),
        publicKey = verifier.getString("publicKey"),
        policyDigest = verifier.getString("policyDigest"),
        profileSequence = sequence,
        allowUnboundStreams = verifier.getBoolean("allowUnboundStreams"),
    )
}

/**
 * The Service runtime's actr.toml. `[verifier]` mirrors the macOS
 * `RealmServiceBinding.configuration` so assurance queries can reach the
 * Verifier; without it `shared.verifier` stays unset.
 */
internal fun runtimeConfig(
    signalingUrl: String,
    issuerUrl: String,
    realm: String,
    dataDir: String,
    serviceType: String,
    stunUrls: List<String>,
    turnUrls: List<String>,
    trustedKeyBase64: String,
    verifier: VerifierConfig?,
): String {
    fun array(values: List<String>) = values.joinToString(", ", "[", "]") { tomlLiteral(it) }
    val base = """
        edition = 1
        [signaling]
        url = ${tomlLiteral(signalingUrl)}
        [issuer_endpoint]
        url = ${tomlLiteral(issuerUrl)}
        [deployment]
        realm = ${tomlLiteral(realm)}
        [hyper]
        data_dir = ${tomlLiteral(dataDir)}
        [discovery]
        visible = false
        [webrtc]
        stun_urls = ${array(stunUrls)}
        turn_urls = ${array(turnUrls)}
        [[acl.rules]]
        permission = "allow"
        type = ${tomlLiteral(serviceType)}
        realm = "self"
        [[trust]]
        kind = "static"
        pubkey_b64 = ${tomlLiteral(trustedKeyBase64)}
    """.trimIndent()
    if (verifier == null) return base
    return base + "\n\n" + """
        [verifier]
        url = ${tomlLiteral(verifier.url)}
        public_key = ${tomlLiteral(verifier.publicKey)}
        policy_digest = ${tomlLiteral(verifier.policyDigest)}
        profile_sequence = ${verifier.profileSequence}
        allow_unbound_streams = ${verifier.allowUnboundStreams}
    """.trimIndent()
}
