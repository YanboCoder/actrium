package io.actrium.app.home

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.Collections

class RealmDiscoverySessionTest {

    private sealed class Result {
        class Success(val payload: String) : Result()
        class Failure(val payload: String) : Result()
    }

    private class Harness(
        val candidates: MutableMap<String, List<RealmDiscoverySession.Candidate>> = mutableMapOf(),
        var assurance: RealmDiscoverySession.AssuranceResult = review(applicationStatus = "PRECHECK_CONTROLLED"),
        var detail: RealmDiscoverySession.AssuranceResult = RealmDiscoverySession.AssuranceResult(
            JSONObject().put("actrId", "2a@realm").put("stateDigestHex", "abc").toString(),
            null,
        ),
    ) {
        val published: MutableList<JSONObject> = Collections.synchronizedList(mutableListOf())
        val assuranceCalls: MutableList<List<String>> = Collections.synchronizedList(mutableListOf())
        val bindingCandidates: MutableMap<String, List<RealmDiscoverySession.Candidate>> = mutableMapOf()
        val bindingLookups: MutableList<String> = Collections.synchronizedList(mutableListOf())
        val detailCalls: MutableList<List<String>> = Collections.synchronizedList(mutableListOf())
        var bindingUnavailable = false
        var discoveryTabOpen = true
        var initialSourceTabId: String? = null
        var sources: List<RealmDiscoverySession.Source> = listOf(
            source("tab-a", "binding-a"),
            source("tab-b", "binding-b"),
        )

        private val session = RealmDiscoverySession(
            scope = CoroutineScope(Dispatchers.Unconfined),
            openSources = { sources },
            isDiscoveryTabOpen = { discoveryTabOpen && it == SystemPage.ActrDiscovery.tabId },
            discoverySourceTabId = { initialSourceTabId },
            connect = { source ->
                RealmDiscoverySession.Endpoint(
                    frontId = "1.${source.realm}",
                    serviceId = "2.${source.realm}",
                    kind = "rpc",
                    discoverCandidates = { actrType -> candidates[actrType].orEmpty() },
                    discoverBinding = { actrType ->
                        bindingLookups += actrType
                        if (bindingUnavailable) {
                            throw io.actrium.actr.ActrException.NotImplemented("no ASP binding")
                        }
                        bindingCandidates[actrType].orEmpty()
                    },
                    applicationAssurance = { _, _, dependencyIds ->
                        assuranceCalls += dependencyIds
                        assurance
                    },
                    assuranceDetail = { frontId, serviceId, actrId, digest ->
                        detailCalls += listOf(frontId, serviceId, actrId, digest)
                        detail
                    },
                )
            },
            publish = { _, payload -> published += JSONObject(payload) },
            now = { 1_000L },
        )

        fun handle(method: String, input: JSONObject, tabId: String = SystemPage.ActrDiscovery.tabId): Result =
            runBlocking {
                val completion = CompletableDeferred<Pair<Boolean, String>>()
                session.handle(tabId, method, input) { completion.complete(it.success to it.payload) }
                val (success, payload) = withTimeout(5_000) { completion.await() }
                if (success) Result.Success(payload) else Result.Failure(payload)
            }

        fun closeTabs(vararg tabIds: String) {
            session.closeTabs(tabIds.toSet())
        }

        fun topologyChanged(sourceTabId: String, bindingId: String) =
            session.topologyChanged(sourceTabId, bindingId)

        fun sourceChanged(sourceTabId: String) = session.sourceChanged(sourceTabId)
    }

    @Test
    fun `listTabs exposes loaded Realm tabs with their bindings`() {
        val result = harness().handle("discoveryTabs", JSONObject()) as Result.Success
        val tabs = JSONArray(result.payload)

        assertEquals(2, tabs.length())
        assertEquals("tab-a", tabs.getJSONObject(0).getString("tabId"))
        assertEquals("binding-a", tabs.getJSONObject(0).getString("bindingId"))
        assertEquals("Realm tab-a", tabs.getJSONObject(0).getString("title"))
        assertEquals("realm@example.test", tabs.getJSONObject(0).getString("realm"))
        assertFalse(tabs.getJSONObject(0).getBoolean("initialSource"))
        assertFalse(tabs.getJSONObject(1).getBoolean("initialSource"))
    }

    @Test
    fun `listTabs marks the source named by the Discovery address`() {
        val harness = harness().apply { initialSourceTabId = "tab-b" }
        val tabs = JSONArray((harness.handle("discoveryTabs", JSONObject()) as Result.Success).payload)

        assertFalse(tabs.getJSONObject(0).getBoolean("initialSource"))
        assertTrue(tabs.getJSONObject(1).getBoolean("initialSource"))
    }

    @Test
    fun `listTabs rejects another tab`() {
        val harness = harness().apply { discoveryTabOpen = false }
        val failure = failureJson(harness.handle("discoveryTabs", JSONObject()))
        assertEquals(RealmDiscoverySession.CODE_CHANGED, failure.getString("code"))
    }

    @Test
    fun `discover publishes progress and returns the graph`() {
        val harness = harness(
            candidates = mutableMapOf(
                "publisher/front@1.0.0" to listOf(
                    RealmDiscoverySession.Candidate(0x2au, REALM),
                    RealmDiscoverySession.Candidate(0x3u, "other@realm"),
                ),
                "publisher/service@1.0.0" to listOf(
                    RealmDiscoverySession.Candidate(0x10u, REALM),
                ),
            ),
        )

        val snapshot = json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))

        assertEquals(REALM, snapshot.getString("realm"))
        assertEquals("7", snapshot.getString("discoveryId"))
        val app = snapshot.getJSONObject("app")
        assertEquals("Sample", app.getString("displayName"))
        assertEquals("provider.example", app.getString("providerId"))
        assertEquals("9007199254740993", app.getString("profileSequence"))
        assertEquals(false, app.has("verifiedProfileBody"))
        val connection = snapshot.getJSONObject("connection")
        assertEquals("1.$REALM", connection.getString("frontId"))
        assertEquals("2.$REALM", connection.getString("serviceId"))
        assertEquals("rpc", connection.getString("kind"))

        val instances = snapshot.getJSONArray("instances")
        assertEquals(2, instances.length())
        assertEquals("publisher/front@1.0.0", instances.getJSONObject(0).getString("actrType"))
        // Only same-Realm candidates survive, rendered as hex serial + realm.
        val frontIds = instances.getJSONObject(0).getJSONArray("actrIds")
        assertEquals(1, frontIds.length())
        assertEquals("2a.$REALM", frontIds.getString(0))
        assertEquals("10.$REALM", instances.getJSONObject(1).getJSONArray("actrIds").getString(0))

        val progress = harness.published.map { it.getJSONObject("update").getString("kind") }
        assertEquals(listOf("profile", "connected", "instances", "instances"), progress)
        assertEquals(7L, harness.published.first().getLong("requestId"))
        // The page reads update.snapshot for the profile event and update.connection
        // only once the live Service connection is known.
        val profileUpdate = harness.published.first().getJSONObject("update")
        assertTrue(profileUpdate.has("snapshot"))
        assertFalse(profileUpdate.has("connection"))
    }

    @Test
    fun `badge dependencies follow declared edges from the Front`() {
        val packages = listOf(
            RealmDiscoverySession.Package(
                reference = "front",
                actrType = "publisher/front@1.0.0",
                dependencies = listOf(RealmDiscoverySession.Dependency("svc", "service")),
            ),
            RealmDiscoverySession.Package(
                reference = "service",
                actrType = "publisher/service@1.0.0",
                dependencies = listOf(RealmDiscoverySession.Dependency("search", "search")),
            ),
            RealmDiscoverySession.Package("search", "publisher/search@1.0.0", emptyList()),
            RealmDiscoverySession.Package(
                "idle",
                "publisher/idle@1.0.0",
                listOf(RealmDiscoverySession.Dependency("other", "other")),
            ),
            RealmDiscoverySession.Package("other", "publisher/other@1.0.0", emptyList()),
        )
        fun source(activeEdges: List<Pair<String, String>>? = null) = RealmDiscoverySession.Source(
            tabId = "tab-a",
            bindingId = "binding-a",
            title = "Realm tab-a",
            realm = REALM,
            frontPackage = "front",
            primaryPackage = "service",
            packages = packages,
            verifierConfigured = true,
            profileJson = "{}",
            packageBytes = ByteArray(0),
            activeEdges = activeEdges,
        )

        val declared = source()
        assertEquals(
            listOf(
                "publisher/front" to "publisher/service",
                "publisher/service" to "publisher/search",
                "publisher/idle" to "publisher/other",
            ),
            declared.dependencyEdges(),
        )
        // No selection: every declared edge is active. The Primary Service and
        // the unreachable branch stay outside the badge.
        assertEquals(listOf("search"), declared.badgeDependencies()?.map { it.reference })
        // Indirect signed packages are inspected through the managed binding.
        assertEquals(setOf("service", "front"), declared.directReferences())
        assertEquals(
            setOf("publisher/search@1.0.0", "publisher/idle@1.0.0", "publisher/other@1.0.0"),
            declared.managedTypes(),
        )
        // Deactivating the Service edge removes the whole downstream branch.
        assertEquals(
            emptyList<String>(),
            source(listOf("publisher/front" to "publisher/service")).badgeDependencies()?.map { it.reference },
        )
        // An empty selection leaves no dependency to consult.
        assertEquals(emptyList<String>(), source(emptyList()).badgeDependencies()?.map { it.reference })
    }

    @Test
    fun `discover publishes the active topology and refreshes it`() {
        val harness = harness()
        val edge = "publisher/front" to "publisher/service"
        harness.sources = listOf(
            source("tab-a", "binding-a", activeEdges = listOf(edge)),
            source("tab-b", "binding-b"),
        )

        val snapshot = json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))
        val edges = snapshot.getJSONArray("activeEdges")
        assertEquals(1, edges.length())
        assertEquals(edge.first, edges.getJSONArray(0).getString(0))
        assertEquals(edge.second, edges.getJSONArray(0).getString(1))

        harness.published.clear()
        harness.topologyChanged("tab-a", "binding-a")
        assertEquals("binding-a", harness.published.single().getString("topologyChanged"))
        // Another source tab's selection never refreshes this Discovery page.
        harness.topologyChanged("tab-b", "binding-b")
        assertEquals(1, harness.published.size)
    }

    @Test
    fun `managed types prefer the binding lookup and fall back to candidates`() {
        val searchType = "publisher/search@1.0.0"
        val base = source("tab-a", "binding-a")
        val managedSource = RealmDiscoverySession.Source(
            tabId = base.tabId,
            bindingId = base.bindingId,
            title = base.title,
            realm = base.realm,
            frontPackage = base.frontPackage,
            primaryPackage = base.primaryPackage,
            packages = base.packages + RealmDiscoverySession.Package(
                reference = "search",
                actrType = searchType,
                dependencies = emptyList(),
            ),
            verifierConfigured = true,
            profileJson = base.profileJson,
            packageBytes = base.packageBytes,
        )
        val harness = harness(
            candidates = mutableMapOf(
                "publisher/front@1.0.0" to listOf(RealmDiscoverySession.Candidate(0x2au, REALM)),
                "publisher/service@1.0.0" to listOf(RealmDiscoverySession.Candidate(0x10u, REALM)),
                searchType to listOf(RealmDiscoverySession.Candidate(0x55u, REALM)),
            ),
        )
        harness.sources = listOf(managedSource, source("tab-b", "binding-b"))
        harness.bindingCandidates[searchType] = listOf(RealmDiscoverySession.Candidate(0x77u, REALM))

        fun searchRow(): JSONObject {
            val snapshot = json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))
            val instances = snapshot.getJSONArray("instances")
            return (0 until instances.length())
                .map { instances.getJSONObject(it) }
                .first { it.getString("actrType") == searchType }
        }

        fun idsOf(row: JSONObject): List<String> {
            val ids = row.getJSONArray("actrIds")
            return (0 until ids.length()).map { ids.getString(it) }
        }

        val managedRow = searchRow()
        assertEquals(listOf("77.$REALM"), idsOf(managedRow))
        assertTrue(managedRow.getBoolean("managedBinding"))
        assertEquals(listOf(searchType), harness.bindingLookups)

        // Only an explicit NotImplemented response permits ACL discovery.
        harness.bindingLookups.clear()
        harness.bindingUnavailable = true
        val fallbackRow = searchRow()
        assertEquals(listOf("55.$REALM"), idsOf(fallbackRow))
        assertFalse(fallbackRow.getBoolean("managedBinding"))
        assertEquals(listOf(searchType), harness.bindingLookups)
    }

    @Test
    fun `discover rejects a replaced Front`() {
        val harness = harness()
        val failure = failureJson(harness.handle("discoveryGraph", graphInput("binding-old", 1)))
        assertEquals(RealmDiscoverySession.CODE_CHANGED, failure.getString("code"))
        assertTrue(harness.published.isEmpty())
    }

    @Test
    fun `assurance echoes the scope and reports the Verifier`() {
        val harness = harness(
            candidates = mutableMapOf(
                "publisher/service@1.0.0" to listOf(RealmDiscoverySession.Candidate(0x2au, REALM)),
            ),
        )
        json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))
        val scope = scope("7")

        val review = json(harness.handle("discoveryAssurance", scope))
        assertEquals(SystemPage.ActrDiscovery.tabId, review.getJSONObject("source").getString("tabId"))
        assertEquals("tab-a", review.getJSONObject("source").getString("sourceTabId"))
        assertEquals("7", review.getJSONObject("source").getString("discoveryId"))
        assertEquals("PRECHECK_CONTROLLED", review.getJSONObject("application").getString("status"))
        assertEquals(1, review.getJSONArray("rows").length())
        assertEquals(listOf("2a.$REALM"), harness.assuranceCalls.single())

        val unconfigured = harness(
            assurance = RealmDiscoverySession.AssuranceResult(null, "VERIFIER_NOT_CONFIGURED"),
        )
        unconfigured.sources = listOf(source("tab-a", "binding-a", verifierConfigured = false))
        json(unconfigured.handle("discoveryGraph", graphInput("binding-a", 7)))
        // The Verifier is never consulted when the Realm does not configure one.
        val reviewed = json(unconfigured.handle("discoveryAssurance", scope))
        assertTrue(unconfigured.assuranceCalls.isEmpty())
        assertEquals("UNKNOWN", reviewed.getJSONObject("application").getString("status"))
        assertEquals("VERIFIER_NOT_CONFIGURED", reviewed.getJSONObject("application").getString("unavailableCode"))
    }

    @Test
    fun `assurance rejects a scope from another discovery request`() {
        val harness = harness()
        json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))

        val failure = failureJson(harness.handle("discoveryAssurance", scope("6")))
        assertEquals(RealmDiscoverySession.CODE_CHANGED, failure.getString("code"))
    }

    @Test
    fun `a source reconnect refreshes only the bound Discovery page`() {
        val harness = harness()
        json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))
        harness.published.clear()

        harness.sourceChanged("tab-a")
        assertEquals("tab-a", harness.published.single().getString("sourceChanged"))
        // Another source tab's reconnect must not reload this graph.
        harness.sourceChanged("tab-b")
        assertEquals(1, harness.published.size)
    }

    @Test
    fun `detail requires a current signed row`() {
        val harness = harness()
        json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))
        val reviewId = json(harness.handle("discoveryAssurance", scope("7"))).getString("reviewId")

        val detail = json(
            harness.handle(
                "discoveryDetail",
                JSONObject(scope("7").toString())
                    .put("reviewId", reviewId)
                    .put("actrId", "2a@realm")
                    .put("expectedStateDigestHex", "abc"),
            ),
        )
        assertEquals(reviewId, detail.getString("reviewId"))
        assertEquals("abc", detail.getJSONObject("evidence").getString("stateDigestHex"))
        // The managed detail stays scoped to this tab's Front and Service.
        assertEquals(
            listOf("1.$REALM", "2.$REALM", "2a@realm", "abc"),
            harness.detailCalls.single(),
        )

        val stale = failureJson(
            harness.handle(
                "discoveryDetail",
                JSONObject(scope("7").toString())
                    .put("reviewId", reviewId)
                    .put("actrId", "2a@realm")
                    .put("expectedStateDigestHex", "def"),
            ),
        )
        assertEquals(RealmDiscoverySession.CODE_STATE_CHANGED, stale.getString("code"))
    }

    @Test
    fun `closing the source tab invalidates assurance`() {
        val harness = harness()
        json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))
        harness.sources = listOf(source("tab-b", "binding-b"))

        val failure = failureJson(harness.handle("discoveryAssurance", scope("7")))
        assertEquals(RealmDiscoverySession.CODE_CHANGED, failure.getString("code"))
    }

    @Test
    fun `closing the Discovery tab rejects queued scopes`() {
        val harness = harness()
        json(harness.handle("discoveryGraph", graphInput("binding-a", 7)))
        harness.closeTabs(SystemPage.ActrDiscovery.tabId)

        val failure = failureJson(harness.handle("discoveryAssurance", scope("7")))
        assertEquals(RealmDiscoverySession.CODE_CHANGED, failure.getString("code"))
        assertNotNull(failure.getString("message"))
    }

    private fun harness(
        candidates: MutableMap<String, List<RealmDiscoverySession.Candidate>> = mutableMapOf(),
        assurance: RealmDiscoverySession.AssuranceResult = review(applicationStatus = "PRECHECK_CONTROLLED"),
    ) = Harness(candidates = candidates, assurance = assurance)

    private fun graphInput(bindingId: String, requestId: Long) = JSONObject()
        .put("sourceTabId", "tab-a")
        .put("sourceBindingId", bindingId)
        .put("requestId", requestId)

    private fun scope(discoveryId: String) = JSONObject()
        .put("tabId", SystemPage.ActrDiscovery.tabId)
        .put("sourceTabId", "tab-a")
        .put("sourceBindingId", "binding-a")
        .put("discoveryId", discoveryId)

    private fun json(result: Result): JSONObject =
        JSONObject((result as? Result.Success)?.payload ?: throw AssertionError("expected success, got $result"))

    private fun failureJson(result: Result): JSONObject {
        val payload = (result as? Result.Failure)?.payload
            ?: throw AssertionError("expected a failure, got ${(result as Result.Success).payload}")
        return JSONObject(payload)
    }

    companion object {
        private const val REALM = "realm@example.test"

        private fun review(applicationStatus: String) = RealmDiscoverySession.AssuranceResult(
            JSONObject()
                .put(
                    "application",
                    JSONObject().put("status", applicationStatus).put("validUntilMs", 4_000_000_000_000L),
                )
                .put(
                    "rows",
                    JSONArray().put(
                        JSONObject()
                            .put("actrId", "2a@realm")
                            .put("status", "PRECHECK_CONTROLLED")
                            .put("stateDigestHex", "abc")
                            .put("validUntilMs", 4_000_000_000_000L)
                            .put("findings", JSONArray()),
                    ),
                )
                .toString(),
            null,
        )

        private fun source(
            tabId: String,
            bindingId: String,
            verifierConfigured: Boolean = true,
            activeEdges: List<Pair<String, String>>? = null,
        ) = RealmDiscoverySession.Source(
            tabId = tabId,
            bindingId = bindingId,
            title = "Realm $tabId",
            realm = REALM,
            frontPackage = "front",
            primaryPackage = "service",
            packages = listOf(
                RealmDiscoverySession.Package(
                    reference = "front",
                    actrType = "publisher/front@1.0.0",
                    dependencies = listOf(RealmDiscoverySession.Dependency("svc", "service")),
                ),
                RealmDiscoverySession.Package(
                    reference = "service",
                    actrType = "publisher/service@1.0.0",
                    dependencies = emptyList(),
                ),
            ),
            verifierConfigured = verifierConfigured,
            profileJson = JSONObject()
                .put("displayName", "Sample")
                .put("providerId", "provider.example")
                .put("profileSequence", "9007199254740993")
                .put("verifiedProfileBody", "not part of the discovery snapshot")
                .toString(),
            packageBytes = ByteArray(0),
            activeEdges = activeEdges,
        )
    }
}
