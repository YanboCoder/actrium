package io.actrium.app.home

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class RealmTabTopologyTest {

    @Test
    fun `defaults to every declared edge`() {
        val topology = requireNotNull(RealmTabTopology.fromProfile(PROFILE))

        assertEquals(
            listOf(
                "publisher/front" to "publisher/service",
                "publisher/service" to "publisher/search",
                "publisher/idle" to "publisher/other",
            ),
            topology.edges(),
        )
    }

    @Test
    fun `a selection must stay inside the declared graph`() {
        val topology = requireNotNull(RealmTabTopology.fromProfile(PROFILE))
        topology.select(listOf(FRONT to SERVICE))

        assertEquals(listOf(FRONT to SERVICE), topology.edges())
        val failure = runCatching { topology.select(listOf(FRONT to IDLE)) }.exceptionOrNull()
        assertTrue(failure is IllegalArgumentException)
        // A rejected selection keeps the previous graph.
        assertEquals(listOf(FRONT to SERVICE), topology.edges())
    }

    @Test
    fun `an empty selection deactivates every edge`() {
        val topology = requireNotNull(RealmTabTopology.fromProfile(PROFILE))
        topology.select(emptyList())

        assertEquals(emptyList<Pair<String, String>>(), topology.edges())
    }

    @Test
    fun `parse edges accepts only unversioned publisher name pairs`() {
        assertEquals(
            listOf(FRONT to SERVICE),
            RealmTabTopology.parseEdges(
                JSONObject().put("edges", JSONArray().put(JSONArray().put(FRONT).put(SERVICE))),
            ),
        )
        assertTrue(
            runCatching {
                RealmTabTopology.parseEdges(
                    JSONObject().put(
                        "edges",
                        JSONArray().put(JSONArray().put("$FRONT@1.0.0").put(SERVICE)),
                    ),
                )
            }.isFailure,
        )
        assertTrue(
            runCatching {
                RealmTabTopology.parseEdges(
                    JSONObject().put("edges", JSONArray().put(JSONArray().put(FRONT))),
                )
            }.isFailure,
        )
        // A malformed payload must not silently deactivate every edge.
        assertTrue(runCatching { RealmTabTopology.parseEdges(JSONObject()) }.isFailure)
        assertNull(RealmTabTopology.fromProfile("{}"))
        assertNull(RealmTabTopology.fromProfile("not json"))
    }

    @Test
    fun `the store resets a replaced Front and closed tabs`() {
        val store = RealmTabTopologies()
        assertEquals(
            listOf(FRONT to SERVICE, SERVICE to SEARCH, IDLE to OTHER),
            store.topology("tab", "rev-1", PROFILE)?.edges(),
        )
        store.select("tab", "rev-1", PROFILE, listOf(FRONT to SERVICE))
        assertEquals(listOf(FRONT to SERVICE), store.activeEdges("tab", "rev-1"))

        // A replaced Front starts from its own declared graph.
        assertNull(store.activeEdges("tab", "rev-2"))
        assertEquals(
            listOf(FRONT to SERVICE, SERVICE to SEARCH, IDLE to OTHER),
            store.topology("tab", "rev-2", PROFILE)?.edges(),
        )
        // The previous revision keeps its selection until the tab closes.
        assertEquals(listOf(FRONT to SERVICE), store.activeEdges("tab", "rev-1"))

        store.clear(setOf("tab"))
        assertNull(store.activeEdges("tab", "rev-1"))
        assertNull(store.activeEdges("tab", "rev-2"))
    }

    private companion object {
        const val FRONT = "publisher/front"
        const val SERVICE = "publisher/service"
        const val SEARCH = "publisher/search"
        const val IDLE = "publisher/idle"
        const val OTHER = "publisher/other"

        val PROFILE: String = JSONObject()
            .put(
                "packages",
                JSONArray()
                    .put(pkg("front", "publisher/front@1.0.0", "svc" to "service"))
                    .put(pkg("service", "publisher/service@1.0.0", "search" to "search"))
                    .put(pkg("search", "publisher/search@1.0.0"))
                    .put(pkg("idle", "publisher/idle@1.0.0", "other" to "other"))
                    .put(pkg("other", "publisher/other@1.0.0")),
            )
            .toString()

        fun pkg(reference: String, actrType: String, vararg dependencies: Pair<String, String>) =
            JSONObject()
                .put("reference", reference)
                .put("actrType", actrType)
                .put(
                    "dependencies",
                    JSONArray().apply {
                        dependencies.forEach { (alias, target) ->
                            put(JSONObject().put("alias", alias).put("targetPackage", target))
                        }
                    },
                )
    }
}
