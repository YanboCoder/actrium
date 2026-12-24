package io.actrium.app.home

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class TabSecurityTest {

    @Test
    fun webVerdictFollowsTheSchemeAndMixedContent() {
        assertEquals(TabSecurityState.Trusted, TabSecurityState.resolve("https://example.com", true))
        assertEquals(TabSecurityState.Fair, TabSecurityState.resolve("https://example.com", false))
        assertEquals(TabSecurityState.Unknown, TabSecurityState.resolve("https://example.com", null))
        assertEquals(TabSecurityState.Warning, TabSecurityState.resolve("http://example.com", true))
        assertEquals(TabSecurityState.Unknown, TabSecurityState.resolve("actr://realm.example/app", true))
        assertEquals(TabSecurityState.Unknown, TabSecurityState.resolve(null, true))
    }

    @Test
    fun assuranceSealsEveryCurrentControlledEndpoint() {
        assertEquals(TabSecurityState.Trusted, assurance("CONTROLLED", "CONTROLLED").stateAt(50))
        assertEquals(TabSecurityState.Fair, assurance("PRECHECK_CONTROLLED", "CONTROLLED").stateAt(50))
        // A proven endpoint past its expiry carries no verdict.
        assertEquals(
            TabSecurityState.Unknown,
            assurance("CONTROLLED", "CONTROLLED", serviceExpiry = 40).stateAt(50),
        )
        assertEquals(TabSecurityState.Unknown, assurance("CONTROLLED", "something").stateAt(50))
        // A status without a signed digest, or without an expiry, proves nothing.
        assertEquals(
            TabSecurityState.Unknown,
            assurance("CONTROLLED", "CONTROLLED", frontDigest = "").stateAt(50),
        )
        assertEquals(
            TabSecurityState.Unknown,
            assurance("CONTROLLED", "CONTROLLED", serviceExpiry = null).stateAt(50),
        )
    }

    @Test
    fun assuranceFollowsActiveDependencies() {
        assertEquals(
            TabSecurityState.Trusted,
            assurance("CONTROLLED", "CONTROLLED", dependencies = mapOf(DEPENDENCY to "CONTROLLED"))
                .stateAt(50),
        )
        assertEquals(
            TabSecurityState.Fair,
            assurance("CONTROLLED", "CONTROLLED", dependencies = mapOf(DEPENDENCY to "PRECHECK_CONTROLLED"))
                .stateAt(50),
        )
        // A current Uncontrolled dependency outranks an Unknown Front.
        assertEquals(
            TabSecurityState.Danger,
            assurance("UNKNOWN", "CONTROLLED", dependencies = mapOf(DEPENDENCY to "UNCONTROLLED"))
                .stateAt(50),
        )
        // Expired, missing or incomplete coverage cannot seal the badge.
        assertEquals(
            TabSecurityState.Unknown,
            assurance(
                "CONTROLLED",
                "CONTROLLED",
                dependencies = mapOf(DEPENDENCY to "CONTROLLED"),
                dependencyExpiry = 40,
            ).stateAt(50),
        )
        assertEquals(
            TabSecurityState.Unknown,
            assurance("CONTROLLED", "CONTROLLED", expectedDependencies = setOf(DEPENDENCY)).stateAt(50),
        )
        assertEquals(
            TabSecurityState.Unknown,
            assurance(
                "CONTROLLED",
                "CONTROLLED",
                dependencies = mapOf(DEPENDENCY to "CONTROLLED"),
                complete = false,
            ).stateAt(50),
        )
    }

    @Test
    fun `nextExpiry reports the earliest live endpoint`() {
        val assurance = assurance(
            "CONTROLLED",
            "CONTROLLED",
            dependencies = mapOf(DEPENDENCY to "CONTROLLED"),
            dependencyExpiry = 200,
        )

        assertEquals(100L, assurance.nextExpiry(0))
        assertEquals(200L, assurance.nextExpiry(100))
        assertNull(assurance.nextExpiry(200))
    }

    @Test
    fun reachableTypesFollowEdgesFromTheFront() {
        val edges = listOf(
            "front" to "service",
            "service" to "search",
            "search" to "service",
            "idle" to "other",
        )

        assertEquals(setOf("front", "service", "search"), RealmAssurance.reachable("front@1.0.0", edges))
        assertFalse("search" in RealmAssurance.reachable("front@1.0.0", edges.take(1)))
        assertFalse("other" in RealmAssurance.reachable("front@1.0.0", edges))
    }

    @Test
    fun assuranceRedPrecheckOutranksEverythingUntilItExpires() {
        assertEquals(TabSecurityState.Danger, assurance("UNCONTROLLED", "CONTROLLED").stateAt(50))
        assertEquals(TabSecurityState.Danger, assurance("CONTROLLED", "UNCONTROLLED").stateAt(50))
        // An expired precheck is not a verdict any more.
        assertEquals(
            TabSecurityState.Unknown,
            assurance("UNCONTROLLED", "CONTROLLED", frontExpiry = 40).stateAt(50),
        )
        // Another Actr's red precheck never colors this tab.
        assertEquals(
            TabSecurityState.Trusted,
            assurance("CONTROLLED", "CONTROLLED", otherStatus = "UNCONTROLLED").stateAt(50),
        )
    }

    @Test
    fun policyTrustsBuiltInPagesAndFollowsWebAddresses() {
        assertEquals(
            TabSecurityState.Trusted,
            TabSecurityPolicy.state("about:actr-discovery/system:actrDiscovery", assurance = null),
        )
        assertEquals(TabSecurityState.Trusted, TabSecurityPolicy.state("https://example.com", null))
        assertEquals(TabSecurityState.Warning, TabSecurityPolicy.state("http://example.com", null))
        assertEquals(TabSecurityState.Unknown, TabSecurityPolicy.state("", null))
        assertEquals(TabSecurityState.Unknown, TabSecurityPolicy.state(null, null))
    }

    @Test
    fun policyShowsTheVerifierVerdictForAnActrApplication() {
        val address = "actr://realm.example/app"
        assertEquals(TabSecurityState.Unknown, TabSecurityPolicy.state(address, assurance = null))
        assertEquals(TabSecurityState.Fair, TabSecurityPolicy.state(address, TabSecurityState.Fair))
        assertEquals(TabSecurityState.Trusted, TabSecurityPolicy.state(address, TabSecurityState.Trusted))
    }

    @Test
    fun discoveryAddressNamesTheSourceTabAndRoundTrips() {
        val address = TabSecurityPolicy.discoveryAddress("tab-a")

        assertEquals("about:actr-discovery/tab-a", address)
        assertEquals("tab-a", SystemPage.discoverySource(address))
        assertEquals(AddressEntry.System(SystemPage.ActrDiscovery, address), AddressEntry.parse(address))
        assertTrue(TabSecurityPolicy.canOpenDiscovery("actr://realm.example/app"))
        assertFalse(TabSecurityPolicy.canOpenDiscovery("https://example.com"))
    }

    private fun assurance(
        front: String,
        service: String,
        frontDigest: String = "a",
        frontExpiry: Long? = 100,
        serviceDigest: String = "b",
        serviceExpiry: Long? = 100,
        otherStatus: String? = null,
        dependencies: Map<String, String> = emptyMap(),
        dependencyExpiry: Long? = 100,
        expectedDependencies: Set<String> = dependencies.keys,
        complete: Boolean = true,
    ): RealmAssurance {
        val rows = JSONArray()
            .put(row(FRONT, front, frontDigest, frontExpiry))
            .put(row(SERVICE, service, serviceDigest, serviceExpiry))
        otherStatus?.let { rows.put(row("9.realm", it, "c", 100)) }
        dependencies.forEach { (actrId, status) ->
            rows.put(row(actrId, status, "c", dependencyExpiry))
        }
        return RealmAssurance.parse(
            json = JSONObject().put("rows", rows).toString(),
            front = FRONT,
            service = SERVICE,
            dependencies = expectedDependencies,
            complete = complete,
        )
    }

    private fun row(actrId: String, status: String, digest: String, expiry: Long?): JSONObject =
        JSONObject()
            .put("actrId", actrId)
            .put("status", status)
            .put("stateDigestHex", digest)
            .put("validUntilMs", expiry ?: JSONObject.NULL)

    private companion object {
        const val FRONT = "1.realm"
        const val SERVICE = "2.realm"
        const val DEPENDENCY = "3.realm"
    }
}
