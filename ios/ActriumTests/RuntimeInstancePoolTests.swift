import XCTest
@testable import Actrium

/// Allocation-rule tests for the in-process RN runtime pool, mirroring the
/// macOS `RendererProcessPool` semantics: canonical system normalization,
/// fingerprint reuse, per-tab binding, and scoped teardown.
final class RuntimeInstancePoolTests: XCTestCase {
    private var pool: RuntimeInstancePool!

    override func setUp() {
        super.setUp()
        pool = RuntimeInstancePool(observeMemoryWarnings: false, scheduleWatchdogs: false)
    }

    override func tearDown() {
        pool = nil
        super.tearDown()
    }

    // MARK: - canonicalFingerprint

    func testCanonicalFingerprintNormalizesSystemPages() {
        XCTAssertEqual(RuntimeInstancePool.canonicalFingerprint("system.history"), "system.*")
        XCTAssertEqual(RuntimeInstancePool.canonicalFingerprint("system.settings"), "system.*")
        XCTAssertEqual(RuntimeInstancePool.canonicalFingerprint("system.globalSearch"), "system.*")
    }

    func testCanonicalFingerprintKeepsNonSystemFingerprints() {
        XCTAssertEqual(RuntimeInstancePool.canonicalFingerprint("script.abc123"), "script.abc123")
        XCTAssertEqual(RuntimeInstancePool.canonicalFingerprint("contract.ask"), "contract.ask")
        XCTAssertEqual(RuntimeInstancePool.canonicalFingerprint("legacy.host"), "legacy.host")
    }

    // MARK: - Reuse

    func testSameFingerprintReusesInstance() {
        let tabA = UUID()
        let tabB = UUID()

        let first = pool.instance(for: tabA, fingerprint: "script.abc")
        let second = pool.instance(for: tabB, fingerprint: "script.abc")

        XCTAssertTrue(first === second)
        XCTAssertEqual(pool.instanceCount, 1)
        XCTAssertEqual(pool.fingerprint(for: tabA), "script.abc")
        XCTAssertEqual(pool.fingerprint(for: tabB), "script.abc")
    }

    func testSystemPagesShareOneInstance() {
        let history = pool.instance(for: UUID(), fingerprint: "system.history")
        let settings = pool.instance(for: UUID(), fingerprint: "system.settings")

        XCTAssertTrue(history === settings)
        XCTAssertEqual(pool.instanceCount, 1)
        XCTAssertTrue(pool.hasInstance(forCanonical: "system.*"))
    }

    func testDifferentScriptHashesGetDifferentInstances() {
        let first = pool.instance(for: UUID(), fingerprint: "script.aaa")
        let second = pool.instance(for: UUID(), fingerprint: "script.bbb")

        XCTAssertFalse(first === second)
        XCTAssertEqual(pool.instanceCount, 2)
    }

    // MARK: - Rebinding

    func testFingerprintChangeRebindsTabToNewInstance() {
        let tabId = UUID()
        let first = pool.instance(for: tabId, fingerprint: "script.aaa")
        let second = pool.instance(for: tabId, fingerprint: "script.bbb")

        XCTAssertFalse(first === second)
        XCTAssertEqual(pool.fingerprint(for: tabId), "script.bbb")
        XCTAssertEqual(pool.instanceCount, 2)
    }

    // MARK: - destroyTab

    func testDestroyTabOnlyClearsItsOwnBinding() {
        let tabA = UUID()
        let tabB = UUID()
        _ = pool.instance(for: tabA, fingerprint: "script.aaa")
        _ = pool.instance(for: tabB, fingerprint: "script.bbb")

        pool.destroyTab(tabId: tabA)

        XCTAssertNil(pool.fingerprint(for: tabA))
        XCTAssertNil(pool.cachedView(tabId: tabA))
        XCTAssertEqual(pool.fingerprint(for: tabB), "script.bbb")
        // Instances stay alive for their remaining tabs.
        XCTAssertEqual(pool.instanceCount, 2)
    }

    func testDestroyTabOnSharedInstanceKeepsOtherTabs() {
        let tabA = UUID()
        let tabB = UUID()
        _ = pool.instance(for: tabA, fingerprint: "script.shared")
        _ = pool.instance(for: tabB, fingerprint: "script.shared")

        pool.destroyTab(tabId: tabA)

        XCTAssertNil(pool.fingerprint(for: tabA))
        XCTAssertEqual(pool.fingerprint(for: tabB), "script.shared")
        XCTAssertEqual(pool.instanceCount, 1)
    }

    func testDestroyUnknownTabIsNoOp() {
        pool.destroyTab(tabId: UUID())
        XCTAssertEqual(pool.instanceCount, 0)
    }

    // MARK: - Instance cap + LRU eviction (phase 3)

    /// Builds an isolated pool with a small cap and no memory-warning hook.
    private func makeCappedPool(_ cap: Int) -> RuntimeInstancePool {
        RuntimeInstancePool(
            maxContentInstances: cap,
            observeMemoryWarnings: false,
            scheduleWatchdogs: false
        )
    }

    func testCapEvictsLeastRecentlyUsedIdleInstance() {
        let pool = makeCappedPool(2)
        let tabA = UUID()
        let tabB = UUID()
        let tabC = UUID()
        _ = pool.instance(for: tabA, fingerprint: "script.aaa")
        usleep(1000)
        _ = pool.instance(for: tabB, fingerprint: "script.bbb")
        pool.destroyTab(tabId: tabA) // aaa becomes idle
        usleep(1000)

        _ = pool.instance(for: tabC, fingerprint: "script.ccc")

        XCTAssertFalse(pool.hasInstance(forCanonical: "script.aaa"))
        XCTAssertTrue(pool.hasInstance(forCanonical: "script.bbb"))
        XCTAssertTrue(pool.hasInstance(forCanonical: "script.ccc"))
        XCTAssertEqual(pool.instanceCount, 2)
    }

    func testCapEvictsOnlyIdleInstancesNotActiveOnes() {
        let pool = makeCappedPool(2)
        let tabA = UUID()
        let tabB = UUID()
        _ = pool.instance(for: tabA, fingerprint: "script.aaa")
        usleep(1000)
        _ = pool.instance(for: tabB, fingerprint: "script.bbb")
        pool.destroyTab(tabId: tabB) // bbb (newer) becomes idle
        usleep(1000)

        _ = pool.instance(for: UUID(), fingerprint: "script.ccc")

        // The idle instance is reclaimed even though aaa is older.
        XCTAssertTrue(pool.hasInstance(forCanonical: "script.aaa"))
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.bbb"))
        XCTAssertEqual(pool.instanceCount, 2)
    }

    func testReuseRefreshesLRUClock() {
        let pool = makeCappedPool(2)
        let tabA = UUID()
        let tabB = UUID()
        _ = pool.instance(for: tabA, fingerprint: "script.aaa")
        usleep(1000)
        _ = pool.instance(for: tabB, fingerprint: "script.bbb")
        pool.destroyTab(tabId: tabA)
        pool.destroyTab(tabId: tabB)
        usleep(1000)
        // Rebind aaa: bbb is now the least recently used idle instance.
        _ = pool.instance(for: tabA, fingerprint: "script.aaa")
        pool.destroyTab(tabId: tabA)
        usleep(1000)

        _ = pool.instance(for: UUID(), fingerprint: "script.ccc")

        XCTAssertTrue(pool.hasInstance(forCanonical: "script.aaa"))
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.bbb"))
    }

    func testActiveInstancesMayTemporarilyExceedCap() {
        let pool = makeCappedPool(2)
        _ = pool.instance(for: UUID(), fingerprint: "script.aaa")
        _ = pool.instance(for: UUID(), fingerprint: "script.bbb")
        _ = pool.instance(for: UUID(), fingerprint: "script.ccc")

        // Nothing idle to reclaim: active demand wins over the cap.
        XCTAssertEqual(pool.instanceCount, 3)
    }

    func testSystemInstanceIsExemptFromCapAndEviction() {
        let pool = makeCappedPool(1)
        let systemTab = UUID()
        let tabA = UUID()
        _ = pool.instance(for: systemTab, fingerprint: "system.history")
        _ = pool.instance(for: tabA, fingerprint: "script.aaa")
        pool.destroyTab(tabId: tabA)
        pool.evictAllIdleInstances(reason: "test")

        XCTAssertTrue(pool.hasInstance(forCanonical: "system.*"))
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.aaa"))
        XCTAssertEqual(pool.fingerprint(for: systemTab), "system.*")
    }

    func testEvictAllIdleInstancesKeepsActiveOnes() {
        let pool = makeCappedPool(5)
        let activeTab = UUID()
        let idleTab = UUID()
        let secondIdleTab = UUID()
        _ = pool.instance(for: activeTab, fingerprint: "script.active")
        _ = pool.instance(for: idleTab, fingerprint: "script.idle")
        _ = pool.instance(for: secondIdleTab, fingerprint: "script.idle2")
        pool.destroyTab(tabId: idleTab)
        pool.destroyTab(tabId: secondIdleTab)

        pool.evictAllIdleInstances(reason: "test")

        XCTAssertTrue(pool.hasInstance(forCanonical: "script.active"))
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.idle"))
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.idle2"))
        XCTAssertEqual(pool.instanceCount, 1)
    }

    func testLegacyHostIsExemptFromCapAndEviction() {
        let pool = makeCappedPool(1)
        _ = pool.instance(for: RuntimeInstancePool.legacyHostFingerprint)
        let tab = UUID()
        _ = pool.instance(for: tab, fingerprint: "script.aaa")
        pool.destroyTab(tabId: tab)

        pool.evictAllIdleInstances(reason: "test")

        XCTAssertTrue(pool.hasInstance(forCanonical: RuntimeInstancePool.legacyHostFingerprint))
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.aaa"))
    }

    // MARK: - Watchdog (phase 2)

    private func makeWatchdogPool(now: @escaping () -> TimeInterval) -> RuntimeInstancePool {
        RuntimeInstancePool(
            observeMemoryWarnings: false,
            scheduleWatchdogs: false,
            now: now
        )
    }

    func testWatchdogAllowsTenSecondStartupGracePeriod() {
        let uptime: TimeInterval = 0
        let pool = makeWatchdogPool(now: { uptime })
        let tab = UUID()
        let instance = pool.instance(for: tab, fingerprint: "script.startup")

        pool.checkWatchdogs(now: 9.999)
        XCTAssertTrue(pool.hasInstance(forCanonical: "script.startup"))
        XCTAssertEqual(pool.rebuildGeneration(for: "script.startup"), 0)

        pool.checkWatchdogs(now: 10)
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.startup"))
        XCTAssertTrue(instance.isDestroyed)
        XCTAssertEqual(pool.fingerprint(for: tab), "script.startup")
        XCTAssertEqual(pool.rebuildGeneration(for: "script.startup"), 1)
    }

    func testFirstHeartbeatStartsFiveSecondDeadline() {
        let uptime: TimeInterval = 0
        let pool = makeWatchdogPool(now: { uptime })
        let tab = UUID()
        let instance = pool.instance(for: tab, fingerprint: "script.heartbeat")

        pool.recordHeartbeat(for: "script.heartbeat", instance: instance, at: 1)
        XCTAssertEqual(instance.firstHeartbeatUptime, 1)
        XCTAssertEqual(instance.lastHeartbeatUptime, 1)
        XCTAssertEqual(instance.watchdogDeadlineUptime, 6)

        pool.checkWatchdogs(now: 5.999)
        XCTAssertTrue(pool.hasInstance(forCanonical: "script.heartbeat"))
        pool.checkWatchdogs(now: 6)
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.heartbeat"))
    }

    func testWatchdogKeepsSharedTabMappingsAndIsolatesOtherFingerprints() {
        let uptime: TimeInterval = 0
        let pool = makeWatchdogPool(now: { uptime })
        let sharedA = UUID()
        let sharedB = UUID()
        let otherTab = UUID()
        let shared = pool.instance(for: sharedA, fingerprint: "script.shared")
        XCTAssertTrue(shared === pool.instance(for: sharedB, fingerprint: "script.shared"))
        let other = pool.instance(for: otherTab, fingerprint: "script.other")
        pool.recordHeartbeat(for: "script.other", instance: other, at: 8)

        pool.checkWatchdogs(now: 10)

        XCTAssertFalse(pool.hasInstance(forCanonical: "script.shared"))
        XCTAssertTrue(pool.hasInstance(forCanonical: "script.other"))
        XCTAssertEqual(pool.fingerprint(for: sharedA), "script.shared")
        XCTAssertEqual(pool.fingerprint(for: sharedB), "script.shared")
        XCTAssertEqual(pool.fingerprint(for: otherTab), "script.other")
        XCTAssertEqual(pool.rebuildGeneration(for: "script.shared"), 1)
        XCTAssertEqual(pool.rebuildGeneration(for: "script.other"), 0)
    }

    func testLateHeartbeatFromDestroyedInstanceCannotFeedReplacement() {
        var uptime: TimeInterval = 0
        let pool = makeWatchdogPool(now: { uptime })
        let tab = UUID()
        let old = pool.instance(for: tab, fingerprint: "script.stale")
        pool.recordHeartbeat(for: "script.stale", instance: old, at: 1)
        pool.checkWatchdogs(now: 6)

        uptime = 6
        let replacement = pool.instance(for: tab, fingerprint: "script.stale")
        pool.recordHeartbeat(for: "script.stale", instance: replacement, at: 7)
        pool.recordHeartbeat(for: "script.stale", instance: old, at: 8)

        // The replacement's deadline is 12. If the old callback were accepted,
        // it would instead remain alive until 13.
        pool.checkWatchdogs(now: 12.001)
        XCTAssertFalse(pool.hasInstance(forCanonical: "script.stale"))
        XCTAssertEqual(pool.rebuildGeneration(for: "script.stale"), 2)
    }

    func testTimedOutIdleInstanceIsReclaimedWithoutRebuildGeneration() {
        let uptime: TimeInterval = 0
        let pool = makeWatchdogPool(now: { uptime })
        let tab = UUID()
        _ = pool.instance(for: tab, fingerprint: "script.idle-timeout")
        pool.destroyTab(tabId: tab)

        pool.checkWatchdogs(now: 10)

        XCTAssertFalse(pool.hasInstance(forCanonical: "script.idle-timeout"))
        XCTAssertEqual(pool.rebuildGeneration(for: "script.idle-timeout"), 0)
        XCTAssertNil(pool.fingerprint(for: tab))
    }
}
