import XCTest
@testable import Actrium

/// Allocation-rule tests for the in-process RN runtime pool, mirroring the
/// macOS `RendererProcessPool` semantics: canonical system normalization,
/// fingerprint reuse, per-tab binding, and scoped teardown.
final class RuntimeInstancePoolTests: XCTestCase {
    private var pool: RuntimeInstancePool!

    override func setUp() {
        super.setUp()
        pool = RuntimeInstancePool()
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
}
