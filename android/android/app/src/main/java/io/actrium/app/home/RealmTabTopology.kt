package io.actrium.app.home

import io.actrium.actr.ActrRefWrapper
import io.actrium.actr.ActrTabTopology
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap

/**
 * The signed App Profile's directed Actr-type graph plus the Front's active
 * selection (macOS `Topology`, Windows `ActrTabTopology`). Edges use
 * unversioned `publisher/name` identities and only declared edges may be
 * selected; until the Front selects a subset every declared edge is active.
 *
 * The same selection is mirrored into the runtime's `ActrTabTopology` when a
 * runtime starts, so Hyper rejects calls outside the active graph.
 */
internal class RealmTabTopology private constructor(
    private val packagesJson: String,
    private val declared: Set<Pair<String, String>>,
) {
    private var active: Set<Pair<String, String>> = declared

    /** The runtime mirror, created when a Service runtime binds this topology. */
    private var native: ActrTabTopology? = null
    private var closed = false

    /** The edges currently active for this Front. */
    @Synchronized
    fun edges(): List<Pair<String, String>> = active.toList()

    /**
     * Replaces the active selection. Rejects anything the signed App Profile
     * did not declare, matching the runtime's topology gate.
     */
    @Synchronized
    fun select(edges: List<Pair<String, String>>) {
        require(edges.all { it in declared }) {
            "The selected topology is not declared by this Front"
        }
        native?.setActiveTopology(edgesJson(edges))
        active = edges.toSet()
    }

    /** Mirrors the current selection into a freshly started runtime. */
    @Synchronized
    fun bind(reference: ActrRefWrapper) {
        check(!closed) { "The application topology was closed" }
        val topology = native ?: ActrTabTopology(packagesJson).also { native = it }
        topology.setActiveTopology(edgesJson(active.toList()))
        reference.bindTabTopology(topology)
    }

    @Synchronized
    fun close() {
        if (closed) return
        closed = true
        native?.close()
        native = null
    }

    companion object {
        private val ACTR_TYPE = Regex("^[^/@\\s]+/[^/@\\s]+$")

        /** The declared graph of [profileJson], or null when it carries no packages. */
        fun fromProfile(profileJson: String): RealmTabTopology? = runCatching {
            val packages = JSONObject(profileJson).optJSONArray("packages") ?: return null
            val types = mutableMapOf<String, String>()
            for (index in 0 until packages.length()) {
                val packageInfo = packages.optJSONObject(index) ?: continue
                val reference = packageInfo.optString("reference")
                val type = packageInfo.optString("actrType").substringBefore('@')
                if (reference.isNotEmpty() && ACTR_TYPE.matches(type)) types[reference] = type
            }
            val edges = mutableSetOf<Pair<String, String>>()
            for (index in 0 until packages.length()) {
                val packageInfo = packages.optJSONObject(index) ?: continue
                val from = types[packageInfo.optString("reference")] ?: continue
                val dependencies = packageInfo.optJSONArray("dependencies") ?: continue
                for (dependencyIndex in 0 until dependencies.length()) {
                    val dependency = dependencies.optJSONObject(dependencyIndex) ?: continue
                    val to = types[dependency.optString("targetPackage")] ?: continue
                    edges += from to to
                }
            }
            RealmTabTopology(packages.toString(), edges)
        }.getOrNull()

        /** Directed `publisher/name` pairs from a `host:tab.setActiveTopology` payload. */
        fun parseEdges(input: JSONObject): List<Pair<String, String>> {
            val edges = requireNotNull(input.optJSONArray("edges")) {
                "Expected directed pairs of publisher/name"
            }
            return (0 until edges.length()).map { index ->
                val pair = edges.optJSONArray(index)
                require(pair != null && pair.length() == 2) {
                    "Expected directed pairs of publisher/name"
                }
                val from = pair.optString(0)
                val to = pair.optString(1)
                require(ACTR_TYPE.matches(from) && ACTR_TYPE.matches(to)) {
                    "Expected directed pairs of publisher/name"
                }
                from to to
            }
        }

        /** `[["publisher/name", "publisher/name"], ...]` for the runtime selection. */
        private fun edgesJson(edges: List<Pair<String, String>>): String = JSONArray().apply {
            edges.forEach { (from, to) -> put(JSONArray().put(from).put(to)) }
        }.toString()
    }
}

/**
 * Per-tab topology state keyed by the Front revision: a replaced Front starts
 * from its own declared graph while an older revision can still finish its
 * calls, and a closed tab never keeps an old selection.
 */
internal class RealmTabTopologies {
    private val entries = ConcurrentHashMap<String, RealmTabTopology>()

    /** The tab's topology, built from [profileJson] on first use. */
    @Synchronized
    fun topology(tabId: String, frontRevision: String, profileJson: String): RealmTabTopology? {
        entries[key(tabId, frontRevision)]?.let { return it }
        val topology = RealmTabTopology.fromProfile(profileJson) ?: return null
        entries[key(tabId, frontRevision)] = topology
        return topology
    }

    /** Applies a Front's selection and returns the active edges. */
    fun select(
        tabId: String,
        frontRevision: String,
        profileJson: String,
        edges: List<Pair<String, String>>,
    ): List<Pair<String, String>> {
        val topology = topology(tabId, frontRevision, profileJson)
            ?: throw IllegalArgumentException("The App Profile has no topology")
        topology.select(edges)
        return topology.edges()
    }

    /** The active edges of [tabId] at [frontRevision], or null before the topology exists. */
    fun activeEdges(tabId: String, frontRevision: String): List<Pair<String, String>>? =
        entries[key(tabId, frontRevision)]?.edges()

    @Synchronized
    fun clear(tabIds: Set<String>) {
        if (tabIds.isEmpty()) return
        val prefixes = tabIds.map { "$it|" }
        entries.keys
            .filter { key -> prefixes.any { key.startsWith(it) } }
            .forEach { key -> entries.remove(key)?.close() }
    }

    @Synchronized
    fun close() {
        entries.values.forEach { it.close() }
        entries.clear()
    }

    private fun key(tabId: String, frontRevision: String) = "$tabId|$frontRevision"
}
