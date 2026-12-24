package io.actrium.app.home

import io.actrium.actr.ActrException
import io.actrium.app.renderer.KeelCapabilityResult
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap

/**
 * Host side of `about:actr-discovery`.
 *
 * Mirrors the macOS `RealmServiceBinding.discoveryReply` and the Windows
 * `ActrDiscoverySession`: the renderer only shapes JSON, while the verified
 * Realm Front, its live Service connection and every Verifier request stay in
 * the host process. State is scoped to the Discovery tab, so a reload of the
 * page, a closed source tab or a replaced Front invalidates queued replies.
 *
 * [openSources], [isDiscoveryTabOpen], [discoverySourceTabId], [connect] and
 * [publish] are invoked on the session's dispatcher (the host main thread);
 * only the Realm RPCs inside [connect] hop to [ioDispatcher].
 */
class RealmDiscoverySession(
    private val scope: CoroutineScope,
    private val openSources: () -> List<Source>,
    private val isDiscoveryTabOpen: (tabId: String) -> Boolean,
    /** The tab a Discovery page was opened for, named in its own address. */
    private val discoverySourceTabId: (discoveryTabId: String) -> String?,
    private val connect: suspend (Source) -> Endpoint,
    private val publish: (discoveryTabId: String, payloadJson: String) -> Unit,
    private val now: () -> Long = System::currentTimeMillis,
    private val ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
) {

    /** A loaded Realm Front tab that can be inspected. */
    class Source(
        val tabId: String,
        val bindingId: String,
        val title: String,
        val realm: String,
        val frontPackage: String,
        val primaryPackage: String,
        val packages: List<Package>,
        val verifierConfigured: Boolean,
        val profileJson: String,
        val packageBytes: ByteArray,
        /** The Front's active edges; null when it selected no topology. */
        val activeEdges: List<Pair<String, String>>? = null,
    ) {
        /** The declared App Profile graph as Actr-type edges from each package to its dependencies. */
        fun dependencyEdges(): List<Pair<String, String>> {
            val types = packages.associate { it.reference to it.actrType.substringBefore('@') }
            return packages.flatMap { packageInfo ->
                val from = types[packageInfo.reference] ?: return@flatMap emptyList()
                packageInfo.dependencies.mapNotNull { dependency ->
                    types[dependency.targetPackage]?.let { to -> from to to }
                }
            }
        }

        /**
         * Packages downstream of the Front for the badge's verdict, excluding
         * the Front and the Primary Service (macOS `badgeInstances`). Only the
         * Front's active edges count; the declared graph is the default until
         * a Front selects a topology.
         */
        fun badgeDependencies(): List<Package>? {
            val front = packages.firstOrNull { it.reference == frontPackage } ?: return null
            val active = RealmAssurance.reachable(front.actrType, activeEdges ?: dependencyEdges())
            return packages.filter {
                it.reference != frontPackage && it.reference != primaryPackage &&
                    it.actrType.substringBefore('@') in active
            }
        }

        /** References the Front declares directly, plus the Front and Primary Service. */
        fun directReferences(): Set<String> {
            val front = packages.firstOrNull { it.reference == frontPackage } ?: return emptySet()
            return front.dependencies.map { it.targetPackage }.toSet() + frontPackage + primaryPackage
        }

        /**
         * Types whose instances the Verifier manages through an ASP binding: a
         * verified Verifier plus a signed package outside the Front's direct
         * references (Windows `DiscoverProfileInstancesAsync`).
         */
        fun managedTypes(): Set<String> {
            if (!verifierConfigured) return emptySet()
            val direct = directReferences()
            return packages.filter { it.reference !in direct }.map { it.actrType }.toSet()
        }
    }

    class Package(
        val reference: String,
        val actrType: String,
        val dependencies: List<Dependency>,
    )

    class Dependency(val alias: String, val targetPackage: String)

    /** Authenticated Front and Service endpoints plus the Verifier calls. */
    class Endpoint(
        val frontId: String,
        val serviceId: String,
        val kind: String,
        val discoverCandidates: suspend (actrType: String) -> List<Candidate>,
        /** Managed binding lookup for indirect package types; null when unsupported. */
        val discoverBinding: (suspend (actrType: String) -> List<Candidate>)? = null,
        val applicationAssurance: suspend (
            frontId: String,
            serviceId: String?,
            dependencyIds: List<String>,
        ) -> AssuranceResult,
        val assuranceDetail: suspend (
            frontId: String,
            serviceId: String,
            actrId: String,
            expectedStateDigestHex: String,
        ) -> AssuranceResult,
    )

    class Candidate(val serialNumber: ULong, val realm: String)

    /** Verified Verifier data or a stable status code. */
    class AssuranceResult(val valueJson: String?, val unavailableCode: String?)

    private class Connection(val frontId: String, val serviceId: String, val kind: String)

    internal class Instances(
        val actrType: String,
        val actrIds: List<String>,
        val limitReached: Boolean,
        val errorMessage: String?,
        val managedBinding: Boolean = false,
    )

    private class Review(val reviewId: Long, val payload: JSONObject, val rows: List<RowKey>)

    private class RowKey(val actrId: String, val digest: String?, val validUntilMs: Long?)

    private class State(val source: Source, val requestId: Long) {
        var connection: Connection? = null
        var instances: List<Instances> = emptyList()
        var review: Review? = null
        var pendingReview: Long? = null
    }

    private val states = ConcurrentHashMap<String, State>()
    private val mutex = Mutex()
    private var reviewSequence = 0L

    /** Runs one `host:system-page` discovery method and completes exactly once. */
    fun handle(
        tabId: String,
        method: String,
        input: JSONObject,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        scope.launch {
            val result = try {
                val payload = when (method) {
                    "discoveryTabs" -> listTabs(tabId)
                    "discoveryGraph" -> discover(
                        discoveryTabId = tabId,
                        sourceTabId = input.getString("sourceTabId"),
                        sourceBindingId = input.getString("sourceBindingId"),
                        requestId = input.getLong("requestId"),
                    )
                    "discoveryAssurance" -> review(tabId, input)
                    "discoveryDetail" -> detail(tabId, input)
                    else -> throw DiscoveryFailure(
                        CODE_UNAVAILABLE,
                        "Unsupported ACTR Discovery operation: $method",
                    )
                }
                KeelCapabilityResult.success(payload.toString())
            } catch (e: CancellationException) {
                KeelCapabilityResult.failure(failureJson(CODE_UNAVAILABLE, "ACTR Discovery was cancelled."))
            } catch (e: Exception) {
                val failure = e as? DiscoveryFailure
                KeelCapabilityResult.failure(
                    failureJson(
                        failure?.code ?: CODE_UNAVAILABLE,
                        failure?.message ?: e.message ?: "ACTR Discovery failed.",
                    ),
                )
            }
            completion(result)
        }
    }

    /** Drops every Discovery tab and source binding that just closed. */
    fun closeTabs(tabIds: Set<String>) {
        val ids = tabIds.toSet()
        if (ids.isEmpty()) return
        states.entries.removeIf { (tabId, state) -> tabId in ids || state.source.tabId in ids }
    }

    /**
     * Tells every open Discovery page bound to [sourceTabId] to rebuild its
     * graph after the Front selected a new topology (Windows
     * `ActrDiscoverySession` source event).
     */
    fun topologyChanged(sourceTabId: String, bindingId: String) {
        val payload = JSONObject().put("topologyChanged", bindingId).toString()
        states.forEach { (discoveryTabId, state) ->
            if (state.source.tabId == sourceTabId && state.source.bindingId == bindingId) {
                publish(discoveryTabId, payload)
            }
        }
    }

    /**
     * Tells every open Discovery page bound to [sourceTabId] that its
     * authenticated connection changed, so it drops the stale snapshot
     * (Windows `ActrDiscoverySession.Refresh` / macOS reconnect watch).
     */
    fun sourceChanged(sourceTabId: String) {
        val payload = JSONObject().put("sourceChanged", sourceTabId).toString()
        states.forEach { (discoveryTabId, state) ->
            if (state.source.tabId == sourceTabId) {
                publish(discoveryTabId, payload)
            }
        }
    }

    private suspend fun listTabs(discoveryTabId: String): JSONArray {
        requireDiscoveryTab(discoveryTabId)
        mutex.withLock { states.remove(discoveryTabId) }
        // macOS RealmDiscoveryTab.initialSource: the page selects the tab it
        // was opened for instead of showing the application picker.
        val initialSource = discoverySourceTabId(discoveryTabId)
        return JSONArray().apply {
            openSources().forEach { source ->
                put(
                    JSONObject()
                        .put("tabId", source.tabId)
                        .put("bindingId", source.bindingId)
                        .put("title", source.title)
                        .put("realm", source.realm)
                        .put("initialSource", source.tabId == initialSource),
                )
            }
        }
    }

    private suspend fun discover(
        discoveryTabId: String,
        sourceTabId: String,
        sourceBindingId: String,
        requestId: Long,
    ): JSONObject {
        requireDiscoveryTab(discoveryTabId)
        val source = openSources().firstOrNull { it.tabId == sourceTabId }
            ?: throw DiscoveryFailure(CODE_CHANGED, "The source application tab is no longer available.")
        if (source.bindingId != sourceBindingId) {
            throw DiscoveryFailure(
                CODE_CHANGED,
                "The application changed. Return to Application Tabs and select it again.",
            )
        }
        val state = State(source, requestId)
        mutex.withLock {
            states[discoveryTabId] = state
            state.pendingReview = null
        }
        // The page applies `update.snapshot`; send the App Profile graph before
        // the slower connection and instance lookups.
        publishProgress(
            discoveryTabId,
            requestId,
            "profile",
            JSONObject().put("snapshot", snapshotJson(source, null, emptyList(), null)),
        )

        val endpoint = try {
            withContext(ioDispatcher) { connect(source) }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            throw DiscoveryFailure(
                CODE_UNAVAILABLE,
                e.message ?: "Could not reach the application service.",
            )
        }
        val connection = Connection(endpoint.frontId, endpoint.serviceId, endpoint.kind)
        mutex.withLock {
            requireState(discoveryTabId, state)
            state.connection = connection
        }
        publishProgress(
            discoveryTabId,
            requestId,
            "connected",
            JSONObject().put("connection", connectionJson(connection)),
        )

        val instances = discoverInstances(
            packages = source.packages,
            realm = source.realm,
            discover = endpoint.discoverCandidates,
            discoverBinding = endpoint.discoverBinding,
            managedTypes = source.managedTypes(),
            ioDispatcher = ioDispatcher,
        ) { lookup ->
            mutex.withLock { requireState(discoveryTabId, state) }
            publishProgress(
                discoveryTabId,
                requestId,
                "instances",
                JSONObject().put("instances", instancesJson(lookup)),
            )
        }

        return mutex.withLock {
            requireState(discoveryTabId, state)
            state.instances = instances
            snapshotJson(source, connection, instances, requestId)
        }
    }

    private suspend fun review(discoveryTabId: String, scope: JSONObject): JSONObject {
        val (state, endpoint) = scopeState(discoveryTabId, scope)
        val source = state.source
        val reviewId = mutex.withLock {
            val next = ++reviewSequence
            state.pendingReview = next
            next
        }
        val connection = mutex.withLock { state.connection }
            ?: throw DiscoveryFailure(CODE_CHANGED, "The Service connection changed. Refresh the graph.")
        val dependencyIds = mutex.withLock { state.instances.flatMap { it.actrIds } }
        val response = if (!source.verifierConfigured) {
            AssuranceResult(null, "VERIFIER_NOT_CONFIGURED")
        } else {
            try {
                withContext(ioDispatcher) {
                    endpoint.applicationAssurance(connection.frontId, connection.serviceId, dependencyIds)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                throw DiscoveryFailure(
                    CODE_UNAVAILABLE,
                    e.message ?: "The Verifier is unavailable.",
                )
            }
        }
        val value = response.valueJson?.let { runCatching { JSONObject(it) }.getOrNull() }
        val application = value?.optJSONObject("application")
            ?: JSONObject()
                .put("status", "UNKNOWN")
                .put("unavailableCode", response.unavailableCode ?: "ASSURANCE_INVALID")
        val rows = value?.optJSONArray("rows") ?: JSONArray()
        val reviewPayload = JSONObject()
            .put("source", JSONObject(scope.toString()))
            .put("reviewId", reviewId.toString())
            .put("application", application)
            .put("rows", rows)
        val keys = (0 until rows.length()).mapNotNull { index ->
            rows.optJSONObject(index)?.let { row ->
                RowKey(
                    actrId = row.optString("actrId"),
                    digest = row.optString("stateDigestHex").takeIf { it.isNotEmpty() },
                    validUntilMs = if (row.has("validUntilMs") && !row.isNull("validUntilMs")) {
                        row.optLong("validUntilMs")
                    } else {
                        null
                    },
                )
            }
        }
        mutex.withLock {
            requireState(discoveryTabId, state)
            if (state.pendingReview != reviewId) {
                throw DiscoveryFailure(CODE_CHANGED, "The Service connection changed. Refresh the graph.")
            }
            state.review = Review(reviewId, reviewPayload, keys)
        }
        return reviewPayload
    }

    private suspend fun detail(discoveryTabId: String, input: JSONObject): JSONObject {
        val (state, endpoint) = scopeState(discoveryTabId, input)
        val reviewId = input.getString("reviewId")
        val actrId = input.getString("actrId")
        val digest = input.getString("expectedStateDigestHex")
        val connection = mutex.withLock {
            val review = state.review
            if (review == null || review.reviewId.toString() != reviewId ||
                review.rows.none { it.actrId == actrId && it.digest == digest && (it.validUntilMs ?: 0) > now() }
            ) {
                throw DiscoveryFailure(CODE_STATE_CHANGED, "The reviewed Actr state is no longer current.")
            }
            state.connection
        } ?: throw DiscoveryFailure(CODE_CHANGED, "The Service connection changed. Refresh the graph.")

        val response = try {
            withContext(ioDispatcher) {
                endpoint.assuranceDetail(connection.frontId, connection.serviceId, actrId, digest)
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            throw DiscoveryFailure(
                CODE_UNAVAILABLE,
                e.message ?: "The Verifier is unavailable.",
            )
        }
        val value = response.valueJson?.let { runCatching { JSONObject(it) }.getOrNull() }
            ?: throw DiscoveryFailure(
                response.unavailableCode ?: "ASSURANCE_INVALID",
                "The Verifier did not return current Actr evidence.",
            )
        mutex.withLock {
            requireState(discoveryTabId, state)
            val latest = state.review
            if (latest == null || latest.reviewId.toString() != reviewId ||
                latest.rows.none { it.actrId == actrId && it.digest == digest && (it.validUntilMs ?: 0) > now() }
            ) {
                throw DiscoveryFailure(CODE_STATE_CHANGED, "The reviewed Actr state is no longer current.")
            }
        }
        return JSONObject().put("reviewId", reviewId).put("evidence", value)
    }

    /** Validates a Verifier scope against the Discovery tab and its source. */
    private suspend fun scopeState(
        discoveryTabId: String,
        scope: JSONObject,
    ): Pair<State, Endpoint> {
        requireDiscoveryTab(discoveryTabId)
        if (scope.optString("tabId") != discoveryTabId) {
            throw DiscoveryFailure(CODE_CHANGED, "The ACTR Discovery tab is no longer available.")
        }
        val state = mutex.withLock { states[discoveryTabId] }
            ?: throw DiscoveryFailure(CODE_CHANGED, "Refresh the graph to discover this application again.")
        val source = state.source
        if (state.requestId.toString() != scope.optString("discoveryId") ||
            source.tabId != scope.optString("sourceTabId") ||
            source.bindingId != scope.optString("sourceBindingId") ||
            !isSourceOpen(source)
        ) {
            throw DiscoveryFailure(CODE_CHANGED, "The selected application tab or Discovery page is no longer available.")
        }
        val endpoint = try {
            withContext(ioDispatcher) { connect(source) }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            throw DiscoveryFailure(CODE_CHANGED, "The Service connection changed. Refresh the graph.")
        }
        val connection = mutex.withLock { state.connection }
        if (connection == null || endpoint.frontId != connection.frontId ||
            endpoint.serviceId != connection.serviceId
        ) {
            throw DiscoveryFailure(CODE_CHANGED, "The Service connection changed. Refresh the graph.")
        }
        return state to endpoint
    }

    private fun requireDiscoveryTab(tabId: String) {
        if (!isDiscoveryTabOpen(tabId)) {
            throw DiscoveryFailure(CODE_CHANGED, "The ACTR Discovery tab is no longer available.")
        }
    }

    private fun isSourceOpen(source: Source): Boolean =
        openSources().any { it.tabId == source.tabId && it.bindingId == source.bindingId }

    private fun requireState(discoveryTabId: String, state: State) {
        if (states[discoveryTabId] !== state) {
            throw DiscoveryFailure(CODE_CHANGED, "The ACTR Discovery page was reloaded.")
        }
    }

    private fun publishProgress(
        discoveryTabId: String,
        requestId: Long,
        kind: String,
        body: JSONObject,
    ) {
        val update = JSONObject(body.toString()).put("kind", kind)
        publish(
            discoveryTabId,
            JSONObject().put("requestId", requestId).put("update", update).toString(),
        )
    }

    private fun snapshotJson(
        source: Source,
        connection: Connection?,
        instances: List<Instances>,
        discoveryId: Long?,
    ): JSONObject {
        val profile = JSONObject(source.profileJson)
        val app = JSONObject()
        for (field in listOf("displayName", "providerId", "profileSequence", "verifierUrl")) {
            if (profile.has(field)) app.put(field, profile.getString(field))
        }
        val snapshot = JSONObject()
            .put("app", app)
            .put("realm", source.realm)
            .put("frontPackage", source.frontPackage)
            .put("primaryPackage", source.primaryPackage)
            .put("packages", JSONArray().apply { source.packages.forEach { put(packageJson(it)) } })
            .put("instances", JSONArray().apply { instances.forEach { put(instancesJson(it)) } })
        source.activeEdges?.let { edges ->
            snapshot.put(
                "activeEdges",
                JSONArray().apply {
                    edges.forEach { (from, to) -> put(JSONArray().put(from).put(to)) }
                },
            )
        }
        connection?.let { snapshot.put("connection", connectionJson(it)) }
        discoveryId?.let { snapshot.put("discoveryId", it.toString()) }
        return snapshot
    }

    private fun packageJson(packageInfo: Package): JSONObject = JSONObject()
        .put("reference", packageInfo.reference)
        .put("actrType", packageInfo.actrType)
        .put(
            "dependencies",
            JSONArray().apply {
                packageInfo.dependencies.forEach { dependency ->
                    put(JSONObject().put("alias", dependency.alias).put("targetPackage", dependency.targetPackage))
                }
            },
        )

    private fun connectionJson(connection: Connection): JSONObject = JSONObject()
        .put("frontId", connection.frontId)
        .put("serviceId", connection.serviceId)
        .put("kind", connection.kind)

    private fun instancesJson(instances: Instances): JSONObject = JSONObject()
        .put("actrType", instances.actrType)
        .put("actrIds", JSONArray(instances.actrIds))
        .put("limitReached", instances.limitReached)
        .put("managedBinding", instances.managedBinding)
        .apply { instances.errorMessage?.let { put("errorMessage", it) } }

    private fun failureJson(code: String, message: String): String =
        JSONObject().put("code", code).put("message", message).toString()

    /** A stable Verifier code (or exception) that surfaces as `error.code` in JS. */
    private class DiscoveryFailure(val code: String, message: String) : Exception(message)

    companion object {
        /** Signaling caps candidates at this size on every platform. */
        private const val CANDIDATE_LIMIT = 64

        /**
         * One candidate lookup per distinct package type, keeping the realm's
         * instances. A type without a reachable route is an ordinary empty
         * lookup; other failures stay on their own row instead of failing the
         * whole graph (macOS `discoverInstances`).
         */
        internal suspend fun discoverInstances(
            packages: List<Package>,
            realm: String,
            discover: suspend (actrType: String) -> List<Candidate>,
            discoverBinding: (suspend (actrType: String) -> List<Candidate>)? = null,
            managedTypes: Set<String> = emptySet(),
            ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
            onInstance: suspend (Instances) -> Unit = {},
        ): List<Instances> {
            val instances = mutableListOf<Instances>()
            for (actrType in packages.map { it.actrType }.distinct().sorted()) {
                val binding = discoverBinding
                var managed = binding != null && actrType in managedTypes
                val lookup = try {
                    val candidates = withContext(ioDispatcher) {
                        if (managed && binding != null) {
                            try {
                                binding(actrType)
                            } catch (e: ActrException.NotImplemented) {
                                // Only an explicit non-ASP response permits
                                // ordinary ACL discovery.
                                managed = false
                                discover(actrType)
                            }
                        } else {
                            discover(actrType)
                        }
                    }
                    Instances(
                        actrType = actrType,
                        actrIds = candidates
                            .filter { it.realm == realm }
                            .map { "${it.serialNumber.toString(16)}.${it.realm}" }
                            .distinct()
                            .sorted(),
                        limitReached = candidates.size >= CANDIDATE_LIMIT,
                        errorMessage = null,
                        managedBinding = managed,
                    )
                } catch (e: CancellationException) {
                    throw e
                } catch (e: ActrException.NotFound) {
                    // A type without a reachable route is an empty lookup.
                    Instances(
                        actrType,
                        emptyList(),
                        limitReached = false,
                        errorMessage = null,
                        managedBinding = managed,
                    )
                } catch (e: Exception) {
                    Instances(
                        actrType,
                        emptyList(),
                        limitReached = false,
                        errorMessage = if (managed) {
                            if (e is ActrException.PermissionDenied) {
                                "Managed binding inspection denied"
                            } else {
                                "Managed binding lookup unavailable"
                            }
                        } else {
                            e.message ?: "Instance lookup failed"
                        },
                        managedBinding = managed,
                    )
                }
                instances += lookup
                onInstance(lookup)
            }
            return instances
        }

        /** The ACTR Discovery page or a source binding changed. */
        const val CODE_CHANGED = "discovery_service_changed"
        const val CODE_STATE_CHANGED = "STATE_CHANGED"
        const val CODE_UNAVAILABLE = "DISCOVERY_UNAVAILABLE"
    }
}
