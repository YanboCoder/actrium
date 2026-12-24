package io.actrium.app.home

import io.actrium.app.renderer.KeelCapabilityHandler
import io.actrium.app.renderer.KeelCapabilityRequest
import io.actrium.app.renderer.KeelCapabilityResult
import org.json.JSONObject

/** Routes Keel's public v1 modules to native shell facilities. */
class KeelCapabilityBroker(
    private val authorizer: GuestPermissionController,
    private val onTabTitle: (tabId: String, title: String) -> Unit,
    private val fileExporter: FileExporter,
    private val serviceInvoker: ServiceInvoker,
    private val clipboardWriter: ClipboardWriter,
    private val localStorage: LocalStorage,
    private val fileImporter: FileImporter,
    private val speechRecognizer: SpeechRecognizer,
    private val textToSpeech: TextToSpeech,
    private val viewStateReporter: ViewStateReporter,
    private val systemPageHandler: SystemPageHandler,
    private val topologySelector: TopologySelector,
    private val isFrontRevisionCurrent: (tabId: String, frontRevision: String) -> Boolean,
) : KeelCapabilityHandler {

    /** Applies the Front's `host:tab.setActiveTopology` selection. */
    fun interface TopologySelector {
        fun select(
            request: KeelCapabilityRequest,
            edges: List<Pair<String, String>>,
            completion: (KeelCapabilityResult) -> Unit,
        )
    }

    interface SystemPageHandler {
        fun open(tabId: String, id: String, completion: (KeelCapabilityResult) -> Unit)
        fun remove(tabId: String, id: String, completion: (KeelCapabilityResult) -> Unit)
        fun setPage(tabId: String, index: Int, completion: (KeelCapabilityResult) -> Unit)

        /** ACTR Discovery graph and Verifier operations for one Discovery tab. */
        fun discovery(
            tabId: String,
            method: String,
            input: JSONObject,
            completion: (KeelCapabilityResult) -> Unit,
        )
    }

    fun interface ViewStateReporter {
        fun report(tabId: String, offsets: Map<String, Pair<Double, Double>>, completion: (KeelCapabilityResult) -> Unit)
    }

    fun interface FileExporter {
        fun save(
            request: KeelCapabilityRequest,
            input: JSONObject,
            completion: (KeelCapabilityResult) -> Unit,
        )
    }

    fun interface ClipboardWriter {
        fun write(request: KeelCapabilityRequest, text: String, completion: (KeelCapabilityResult) -> Unit)
    }

    fun interface LocalStorage {
        fun perform(
            request: KeelCapabilityRequest,
            operation: String,
            input: JSONObject,
            completion: (KeelCapabilityResult) -> Unit,
        )
    }

    interface FileImporter {
        fun pick(request: KeelCapabilityRequest, input: JSONObject, completion: (KeelCapabilityResult) -> Unit)
        fun openPreview(
            request: KeelCapabilityRequest,
            fileId: String,
            reference: Boolean,
            external: Boolean,
            page: String?,
            placement: JSONObject?,
            completion: (KeelCapabilityResult) -> Unit,
        )
        fun release(request: KeelCapabilityRequest, fileId: String, reference: Boolean, completion: (KeelCapabilityResult) -> Unit)
        fun read(request: KeelCapabilityRequest, fileId: String, offset: Long, completion: (KeelCapabilityResult) -> Unit)
        fun thumbnail(request: KeelCapabilityRequest, fileId: String, completion: (KeelCapabilityResult) -> Unit)

        /** Open an attachment for host-driven upload streaming. Caller must close. */
        fun openUpload(request: KeelCapabilityRequest, fileId: String): UploadSource

        class UploadSource(
            val size: Long,
            val name: String,
            private val descriptor: android.os.ParcelFileDescriptor,
            private val expectedStat: android.system.StructStat? = null,
        ) : java.io.Closeable {
            @Throws(java.io.IOException::class)
            fun read(offset: Long, count: Int): ByteArray {
                expectedStat?.let { GuestSelectedFile.checkUnchanged(descriptor.fileDescriptor, it) }
                val data = GuestSelectedFile.readAt(descriptor.fileDescriptor, offset, size, count)
                expectedStat?.let { GuestSelectedFile.checkUnchanged(descriptor.fileDescriptor, it) }
                return data
            }

            /** Bounded stream for BitmapFactory bounds probing and downsampling. */
            fun openStream(): java.io.InputStream =
                GuestSelectedFile.stream(descriptor.fileDescriptor, size)

            override fun close() {
                descriptor.close()
            }
        }
    }

    interface SpeechRecognizer {
        fun recognize(
            request: KeelCapabilityRequest,
            sessionId: String,
            locale: String?,
            continuous: Boolean,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun stop(request: KeelCapabilityRequest, completion: (KeelCapabilityResult) -> Unit)
    }

    interface TextToSpeech {
        fun speak(
            request: KeelCapabilityRequest,
            sessionId: String,
            text: String,
            locale: String?,
            voice: String,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun stop(request: KeelCapabilityRequest, sessionId: String, completion: (KeelCapabilityResult) -> Unit)
    }

    interface ServiceInvoker {
        fun invoke(
            request: KeelCapabilityRequest,
            route: String,
            operation: String,
            payloadBase64: String,
            timeoutMs: Long,
            uploadId: String?,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun subscribeEvents(
            request: KeelCapabilityRequest,
            events: List<String>,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun unsubscribeEvents(
            request: KeelCapabilityRequest,
            subscriptionId: String,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun registerStream(
            request: KeelCapabilityRequest,
            streamId: String,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun unregisterStream(
            request: KeelCapabilityRequest,
            streamId: String,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun sendUpload(
            request: KeelCapabilityRequest,
            uploadId: String,
            streamId: String,
            chunkSize: Int,
            payloadBase64: String?,
            fileSource: FileImporter.UploadSource?,
            completion: (KeelCapabilityResult) -> Unit,
        )

        fun closeUpload(
            request: KeelCapabilityRequest,
            uploadId: String,
            completion: (KeelCapabilityResult) -> Unit,
        )
    }

    override fun handle(
        request: KeelCapabilityRequest,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        if (!isFrontRevisionCurrent(request.tabId, request.frontRevision)) {
            completion(KeelCapabilityResult.failure("The Front is no longer active"))
            return
        }
        val input = lazy { JSONObject(request.payloadJson) }
        if (request.moduleId == "host:authorization" && request.method == "authorize") {
            try {
                authorizer.authorize(request, input.value.getString("capability"), completion)
            } catch (e: Exception) {
                completion(KeelCapabilityResult.failure(e.message ?: "Invalid authorization input"))
            }
            return
        }
        // Host-internal ScrollRecoveryProvider report, not a guest-callable capability.
        if (request.moduleId == "host:tab" && request.method == "reportViewState") {
            try {
                viewStateReporter.report(request.tabId, parseScrollOffsets(input.value), completion)
            } catch (e: Exception) {
                completion(KeelCapabilityResult.failure(e.message ?: "Invalid view state input"))
            }
            return
        }
        // Host-internal system-page actions (about:history / about:bookmarks).
        // Only package-less system tabs on the dedicated system origin qualify.
        if (request.moduleId == "host:system-page") {
            if (!isSystemPageRequest(request)) {
                completion(KeelCapabilityResult.failure("The tab is not a system page"))
                return
            }
            try {
                dispatchSystemPage(request, input.value, completion)
            } catch (e: Exception) {
                completion(KeelCapabilityResult.failure(e.message ?: "Invalid system page input"))
            }
            return
        }
        val capability = requiredCapability(request)
        if (capability == null) {
            completion(
                KeelCapabilityResult.failure(
                    "Unsupported Keel capability: ${request.moduleId}.${request.method}",
                ),
            )
            return
        }
        authorizer.authorize(request, capability) { authorization ->
            if (!authorization.success) {
                completion(authorization)
                return@authorize
            }
            if (!isFrontRevisionCurrent(request.tabId, request.frontRevision)) {
                completion(KeelCapabilityResult.failure("The Front changed before capability dispatch"))
                return@authorize
            }
            try {
                dispatch(request, input.value, completion)
            } catch (e: Exception) {
                completion(KeelCapabilityResult.failure(e.message ?: "Invalid capability input"))
            }
        }
    }

    private fun requiredCapability(request: KeelCapabilityRequest): String? = when {
        request.moduleId == "host:service" || request.moduleId.startsWith(SERVICE_PREFIX) -> when (request.method) {
            "call" -> "service.call"
            "subscribeEvents", "unsubscribeEvents" -> "service.on"
            else -> null
        }
        request.moduleId == "host:service-stream" -> when (request.method) {
            "register", "unregister", "onChunk", "send", "closeUpload" ->
                "${request.moduleId}.${request.method}"
            else -> null
        }
        request.moduleId == "host:clipboard" && request.method == "writeText" -> "host:clipboard.write"
        request.moduleId == "host:tab" && request.method == "setTitle" -> "host:tab.setTitle"
        request.moduleId == "host:tab" && request.method == "setActiveTopology" -> "host:tab.setActiveTopology"
        request.moduleId == "host:local-storage" && request.method in LOCAL_STORAGE_METHODS ->
            "${request.moduleId}.${request.method}"
        request.moduleId == "host:speech" && request.method in setOf("recognize", "stop") ->
            "${request.moduleId}.${request.method}"
        request.moduleId == "host:tts" && request.method in setOf("speak", "stop") ->
            "${request.moduleId}.${request.method}"
        request.moduleId == "host:file-import" && request.method in setOf("pick", "read", "thumbnail", "openPreview", "release") ->
            "${request.moduleId}.${request.method}"
        request.moduleId == "host:file-export" && request.method == "save" -> "host:file-export.save"
        else -> null
    }

    private fun dispatch(
        request: KeelCapabilityRequest,
        input: JSONObject,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        when {
            request.moduleId == "host:tab" && request.method == "setTitle" -> {
                val title = input.getString("title")
                require(title.toByteArray(Charsets.UTF_8).size <= 256) { "The tab title is too long" }
                onTabTitle(request.tabId, title)
                completion(KeelCapabilityResult.success())
            }
            request.moduleId == "host:tab" && request.method == "setActiveTopology" -> {
                topologySelector.select(request, RealmTabTopology.parseEdges(input), completion)
            }
            request.moduleId == "host:file-export" && request.method == "save" -> {
                fileExporter.save(request, input, completion)
            }
            request.moduleId == "host:clipboard" && request.method == "writeText" -> {
                clipboardWriter.write(request, input.getString("text"), completion)
            }
            request.moduleId == "host:local-storage" && request.method in LOCAL_STORAGE_METHODS -> {
                localStorage.perform(request, request.method, input, completion)
            }
            request.moduleId == "host:file-import" && request.method == "pick" -> {
                fileImporter.pick(request, input, completion)
            }
            request.moduleId == "host:file-import" && request.method == "read" -> {
                fileImporter.read(request, input.getString("fileId"), input.getLong("offset"), completion)
            }
            request.moduleId == "host:file-import" && request.method == "thumbnail" -> {
                fileImporter.thumbnail(request, input.getString("fileId"), completion)
            }
            request.moduleId == "host:file-import" && request.method == "openPreview" -> {
                fileImporter.openPreview(
                    request,
                    input.getString("fileId"),
                    input.optBoolean("reference", false),
                    input.optBoolean("external", false),
                    if (input.has("page")) input.getString("page") else null,
                    if (input.has("placement")) input.getJSONObject("placement") else null,
                    completion,
                )
            }
            request.moduleId == "host:file-import" && request.method == "release" -> {
                fileImporter.release(
                    request,
                    input.getString("fileId"),
                    input.optBoolean("reference", false),
                    completion,
                )
            }
            request.moduleId == "host:file-import" && request.method == "read" -> {
                fileImporter.read(
                    request,
                    input.getString("fileId"),
                    input.getLong("offset"),
                    completion,
                )
            }
            request.moduleId == "host:file-import" && request.method == "thumbnail" -> {
                fileImporter.thumbnail(request, input.getString("fileId"), completion)
            }
            request.moduleId == "host:speech" && request.method == "recognize" -> {
                speechRecognizer.recognize(
                    request,
                    input.getString("sessionId"),
                    if (input.has("locale") && !input.isNull("locale")) input.getString("locale") else null,
                    input.optBoolean("continuous", false),
                    completion,
                )
            }
            request.moduleId == "host:speech" && request.method == "stop" -> {
                speechRecognizer.stop(request, completion)
            }
            request.moduleId == "host:tts" && request.method == "speak" -> {
                textToSpeech.speak(
                    request,
                    input.getString("sessionId"),
                    input.getString("text"),
                    if (input.has("locale") && !input.isNull("locale")) input.getString("locale") else null,
                    input.optString("voice", "system"),
                    completion,
                )
            }
            request.moduleId == "host:tts" && request.method == "stop" -> {
                textToSpeech.stop(request, input.getString("sessionId"), completion)
            }
            request.moduleId == "host:service" && request.method == "subscribeEvents" -> {
                val values = input.getJSONArray("events")
                val events = (0 until values.length()).map { values.getString(it) }
                serviceInvoker.subscribeEvents(request, events, completion)
            }
            request.moduleId == "host:service" && request.method == "unsubscribeEvents" -> {
                serviceInvoker.unsubscribeEvents(request, input.getString("subscriptionId"), completion)
            }
            request.moduleId == "host:service-stream" && request.method == "register" -> {
                serviceInvoker.registerStream(request, input.getString("streamId"), completion)
            }
            request.moduleId == "host:service-stream" && request.method == "unregister" -> {
                serviceInvoker.unregisterStream(request, input.getString("streamId"), completion)
            }
            request.moduleId == "host:service-stream" && request.method == "send" -> {
                val hasPayload = input.has("payloadBase64") && !input.isNull("payloadBase64")
                val hasFile = input.has("fileId") && !input.isNull("fileId")
                require(hasPayload xor hasFile) { "The Service upload accepts one file source" }
                val fileSource = if (hasFile) {
                    fileImporter.openUpload(request, input.getString("fileId"))
                } else null
                try {
                    serviceInvoker.sendUpload(
                        request,
                        input.getString("uploadId"),
                        input.getString("streamId"),
                        input.getInt("chunkSize"),
                        if (hasPayload) input.getString("payloadBase64") else null,
                        fileSource,
                        completion,
                    )
                } catch (e: Exception) {
                    fileSource?.close()
                    throw e
                }
            }
            request.moduleId == "host:service-stream" && request.method == "closeUpload" -> {
                serviceInvoker.closeUpload(request, input.getString("uploadId"), completion)
            }
            (request.moduleId == "host:service" || request.moduleId.startsWith(SERVICE_PREFIX)) &&
                request.method == "call" -> {
                val route = if (request.moduleId.startsWith(SERVICE_PREFIX)) {
                    decodeServiceRoute(request.moduleId)
                } else {
                    input.getString("route")
                }
                val timeoutMs = input.optLong("timeoutMs", DEFAULT_SERVICE_TIMEOUT_MS)
                require(timeoutMs > 0 && timeoutMs <= MAX_SERVICE_TIMEOUT_MS) { "Invalid Service timeout" }
                val upload = input.optJSONObject("upload")
                val operation = upload?.optString("action") ?: "call"
                require(operation in setOf("call", "open", "continue")) { "Invalid Service upload action" }
                serviceInvoker.invoke(
                    request = request,
                    route = route,
                    operation = operation,
                    payloadBase64 = input.getString("payloadBase64"),
                    timeoutMs = timeoutMs,
                    uploadId = upload?.optString("uploadId")?.takeIf { it.isNotEmpty() },
                    completion = completion,
                )
            }
            else -> completion(
                KeelCapabilityResult.failure(
                    "The Android host method is not available yet: ${request.moduleId}.${request.method}",
                ),
            )
        }
    }

    private fun isSystemPageRequest(request: KeelCapabilityRequest): Boolean {
        if (request.fingerprint != SystemPage.SYSTEM_PAGE_FINGERPRINT || request.packageBytes != null) return false
        return runCatching {
            JSONObject(request.profileJson ?: "{}").has("systemAppType")
        }.getOrDefault(false)
    }

    private fun dispatchSystemPage(
        request: KeelCapabilityRequest,
        input: JSONObject,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        when (request.method) {
            "open" -> systemPageHandler.open(request.tabId, input.getString("id"), completion)
            "remove" -> systemPageHandler.remove(request.tabId, input.getString("id"), completion)
            "setPage" -> systemPageHandler.setPage(request.tabId, input.getInt("index"), completion)
            "discoveryTabs", "discoveryGraph", "discoveryAssurance", "discoveryDetail" -> {
                // Discovery exposes Realm internals, so only the dedicated
                // about:actr-discovery tab may ask for it.
                if (!isActrDiscoveryRequest(request)) {
                    completion(KeelCapabilityResult.failure("The tab is not the ACTR Discovery page"))
                    return
                }
                systemPageHandler.discovery(request.tabId, request.method, input, completion)
            }
            else -> completion(
                KeelCapabilityResult.failure("Unsupported system page method: ${request.method}"),
            )
        }
    }

    private fun isActrDiscoveryRequest(request: KeelCapabilityRequest): Boolean = runCatching {
        JSONObject(request.profileJson ?: "{}").optString("systemAppType") == SystemPage.ActrDiscovery.appType
    }.getOrDefault(false)

    private fun decodeServiceRoute(moduleId: String): String {
        val encoded = moduleId.removePrefix(SERVICE_PREFIX)
        require(encoded.isNotEmpty() && encoded.length % 2 == 0 && encoded.all { it in HEX }) {
            "Invalid fixed Service route"
        }
        val bytes = encoded.chunked(2).map { it.toInt(16).toByte() }.toByteArray()
        return String(bytes, Charsets.UTF_8).also { route ->
            require(SERVICE_ROUTE.matches(route)) { "Invalid fixed Service route" }
        }
    }

    private fun parseScrollOffsets(input: JSONObject): Map<String, Pair<Double, Double>> {
        val json = input.optJSONObject("scrollOffsets") ?: return emptyMap()
        require(json.length() <= MAX_SCROLL_CONTAINERS) { "Too many scroll containers" }
        val offsets = mutableMapOf<String, Pair<Double, Double>>()
        json.keys().forEach { key ->
            require(key.isNotBlank() && key.length <= MAX_SCROLL_KEY_LENGTH) {
                "Invalid scroll container ID"
            }
            val value = json.optJSONObject(key) ?: error("Invalid scroll offset")
            val x = value.optDouble("x", Double.NaN)
            val y = value.optDouble("y", Double.NaN)
            require(x.isFinite() && y.isFinite() && kotlin.math.abs(x) <= MAX_SCROLL_OFFSET &&
                kotlin.math.abs(y) <= MAX_SCROLL_OFFSET) { "Invalid scroll offset" }
            offsets[key] = x to y
        }
        return offsets
    }

    companion object {
        private const val SERVICE_PREFIX = "host:service/"
        private const val HEX = "0123456789abcdef"
        private const val DEFAULT_SERVICE_TIMEOUT_MS = 30_000L
        private const val MAX_SERVICE_TIMEOUT_MS = 300_000L
        private const val MAX_SCROLL_CONTAINERS = 32
        private const val MAX_SCROLL_KEY_LENGTH = 128
        private const val MAX_SCROLL_OFFSET = 10_000_000.0
        private val LOCAL_STORAGE_METHODS = setOf("getItem", "setItem", "removeItem", "replaceItems")
        private val SERVICE_ROUTE = Regex("[A-Za-z_][A-Za-z0-9_-]*(\\.[A-Za-z_][A-Za-z0-9_-]*)+")
    }
}
