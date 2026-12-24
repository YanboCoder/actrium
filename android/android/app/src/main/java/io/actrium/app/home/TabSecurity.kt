package io.actrium.app.home

import org.json.JSONArray
import org.json.JSONObject

/**
 * What the displayed page says about its transport security. Mirrors the
 * macOS `TabSecurityState` and the Windows `BrowserTabSecurityState`: the
 * address-bar capsule and the page menu's first row draw the same verdicts.
 */
internal enum class TabSecurityState {
    /** Address bar only: the tab is displaying an error page. */
    Unavailable,

    /** A built-in page, or an HTTPS document carrying only secure content. */
    Trusted,

    /** HTTPS that still pulls in insecure content. */
    Fair,

    /** Plain HTTP. */
    Warning,

    /** An authenticated ACTR endpoint has a red precheck. */
    Danger,

    /** Nothing settled yet, or the address carries no verdict. */
    Unknown,
    ;

    companion object {
        /** Verdict from the address scheme plus the web view's mixed-content answer. */
        fun resolve(address: String?, hasOnlySecureContent: Boolean?): TabSecurityState =
            when (schemeOf(address)) {
                "https" -> when (hasOnlySecureContent) {
                    null -> Unknown
                    true -> Trusted
                    false -> Fair
                }
                "http" -> Warning
                else -> Unknown
            }
    }
}

/** Lowercase scheme of [address]; null when there is no `scheme:` prefix. */
internal fun schemeOf(address: String?): String? {
    val trimmed = address?.trim().orEmpty()
    val separator = trimmed.indexOf(':')
    if (separator <= 0) return null
    return trimmed.substring(0, separator).lowercase()
}

/**
 * The Verifier answer behind a tab's badge (macOS `RealmAssurance`).
 *
 * The Service returns the application health plus one row per Actr. The rows
 * for the tab's Front, Service and active dependency endpoints decide the
 * badge: a current red precheck makes it [TabSecurityState.Danger]; every
 * expected endpoint must be current and controlled, with a precheck-controlled
 * one keeping it [TabSecurityState.Fair]. A missing, unsigned or expired
 * endpoint, or an incomplete dependency coverage, is [TabSecurityState.Unknown]
 * (matching the macOS and Windows badge rules).
 */
internal class RealmAssurance private constructor(
    private val endpoints: List<Endpoint>,
    private val complete: Boolean,
) {
    private class Endpoint(val state: TabSecurityState, val validUntilMs: Long)

    /** The earliest endpoint expiry after [nowMs], or null when none remains. */
    fun nextExpiry(nowMs: Long): Long? =
        endpoints.mapNotNull { it.validUntilMs.takeIf { expiry -> expiry > nowMs } }.minOrNull()

    /** The verdict for the endpoints still valid at [nowMs]. */
    fun stateAt(nowMs: Long): TabSecurityState {
        val current = endpoints.filter { it.validUntilMs > nowMs }.map { it.state }
        if (current.contains(TabSecurityState.Danger)) return TabSecurityState.Danger
        if (!complete || current.size != endpoints.size) return TabSecurityState.Unknown
        if (current.any { it != TabSecurityState.Trusted && it != TabSecurityState.Fair }) {
            return TabSecurityState.Unknown
        }
        return if (current.contains(TabSecurityState.Fair)) {
            TabSecurityState.Fair
        } else {
            TabSecurityState.Trusted
        }
    }

    companion object {
        /**
         * Actr types reachable from [frontType] through [edges] (macOS
         * `RealmAssurance.reachable`): a cycle ends at its first visit and an
         * edge out of the reached set never contributes.
         */
        fun reachable(frontType: String, edges: List<Pair<String, String>>): Set<String> {
            val targets = edges.groupBy({ it.first }, { it.second })
            val pending = ArrayDeque(listOf(frontType.substringBefore('@')))
            val active = mutableSetOf<String>()
            while (pending.isNotEmpty()) {
                val type = pending.removeLast()
                if (!active.add(type)) continue
                targets[type]?.forEach(pending::addLast)
            }
            return active
        }

        /**
         * Reads the Verifier's `{application, rows}` payload for the tab's
         * Front, Service and [dependencies]. A row only counts when the
         * Verifier signed a state digest with an expiry: a missing, unsigned or
         * expired row carries no verdict. [complete] fails closed when the
         * dependency discovery around the request did not cover every Actr.
         */
        fun parse(
            json: String,
            front: String,
            service: String,
            dependencies: Set<String> = emptySet(),
            complete: Boolean = true,
        ): RealmAssurance {
            val rows = JSONObject(json).optJSONArray("rows") ?: JSONArray()
            val rowsById = (0 until rows.length())
                .mapNotNull { rows.optJSONObject(it) }
                .groupBy { it.optString("actrId") }
            val ids = dependencies + front + service
            val endpoints = ids.map { id ->
                val row = rowsById[id]?.firstOrNull()
                if (row == null || row.optString("stateDigestHex").isEmpty() ||
                    !row.has("validUntilMs") || row.isNull("validUntilMs")
                ) {
                    Endpoint(TabSecurityState.Unknown, validUntilMs = 0)
                } else {
                    Endpoint(
                        state = when (row.optString("status")) {
                            "CONTROLLED" -> TabSecurityState.Trusted
                            "PRECHECK_CONTROLLED" -> TabSecurityState.Fair
                            "UNCONTROLLED" -> TabSecurityState.Danger
                            else -> TabSecurityState.Unknown
                        },
                        validUntilMs = row.optLong("validUntilMs"),
                    )
                }
            }
            return RealmAssurance(endpoints, complete && ids.all(rowsById::containsKey))
        }
    }
}

/**
 * Pure rules for the address-bar security capsule and the page menu's first
 * row (macOS `Tab.securityBadgeState` and `BrowserViewModel.openDiscovery`).
 */
internal object TabSecurityPolicy {

    /**
     * The badge verdict for the tab whose address is [address], with
     * [assurance] being the Verifier verdict cached for that tab.
     *
     * The content type comes from the address, matching how this shell routes
     * tabs: built-in `about:` pages are trusted, a web page follows its scheme,
     * and an ACTR application shows its Verifier answer until one arrives.
     */
    fun state(address: String?, assurance: TabSecurityState?): TabSecurityState =
        when (address?.let(AddressEntry::parse)) {
            is AddressEntry.System -> TabSecurityState.Trusted
            is AddressEntry.Web -> TabSecurityState.resolve(
                address,
                // The WebView exposes no per-page mixed-content answer, but its
                // default MIXED_CONTENT_NEVER_ALLOW policy refuses insecure
                // subresources, so an https document renders only secure content.
                hasOnlySecureContent = true,
            )
            is AddressEntry.Realm -> assurance ?: TabSecurityState.Unknown
            else -> TabSecurityState.Unknown
        }

    /** Whether [address] names an ACTR application the Discovery page can inspect. */
    fun canOpenDiscovery(address: String?): Boolean =
        address?.let(AddressEntry::parse) is AddressEntry.Realm

    /** The Discovery page opened for [tabId] (macOS `openDiscovery`). */
    fun discoveryAddress(tabId: String): String =
        "${SystemPage.ActrDiscovery.aboutUrl}/$tabId"
}
