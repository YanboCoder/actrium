import XCTest
@testable import Actrium

final class CapabilitySessionGrantStoreTests: XCTestCase {
    func testDecisionsIncreaseRevisionAndRemainIsolatedByTab() {
        let store = CapabilitySessionGrantStore()
        let tabA = UUID()
        let tabB = UUID()

        XCTAssertEqual(store.snapshot(for: tabA).revision, 1)
        XCTAssertEqual(store.snapshot(for: tabA).grants, [:])

        let allowed = store.recordDecision(
            tabId: tabA,
            capability: "host:file-import.pick",
            granted: true
        )
        XCTAssertEqual(allowed.revision, 2)
        XCTAssertEqual(allowed.grants, ["host:file-import.pick": "granted"])
        XCTAssertEqual(store.snapshot(for: tabB).grants, [:])

        let denied = store.recordDecision(
            tabId: tabB,
            capability: "host:file-import.pick",
            granted: false
        )
        XCTAssertEqual(denied.revision, 3)
        XCTAssertEqual(store.snapshot(for: tabA).grants, ["host:file-import.pick": "granted"])
        XCTAssertEqual(store.snapshot(for: tabB).grants, ["host:file-import.pick": "denied"])

        let changed = store.recordDecision(
            tabId: tabA,
            capability: "host:file-import.pick",
            granted: false
        )
        XCTAssertEqual(changed.revision, 4)
        XCTAssertEqual(changed.grants, ["host:file-import.pick": "denied"])
        XCTAssertEqual(store.snapshot(for: tabB).revision, 4)
    }

    func testClearingTabRemovesOnlyItsDecisionsAndAdvancesRevision() {
        let store = CapabilitySessionGrantStore()
        let tabA = UUID()
        let tabB = UUID()
        store.recordDecision(tabId: tabA, capability: "host:file-import.pick", granted: true)
        store.recordDecision(tabId: tabB, capability: "host:file-import.pick", granted: false)

        store.clear(tabId: tabA)

        XCTAssertEqual(store.revision, 4)
        XCTAssertEqual(store.snapshot(for: tabA).grants, [:])
        XCTAssertEqual(store.snapshot(for: tabB).grants, ["host:file-import.pick": "denied"])

        store.clear(tabId: tabA)
        XCTAssertEqual(store.revision, 4)

        store.clear(tabId: tabB)
        XCTAssertEqual(store.revision, 5)
        XCTAssertEqual(store.snapshot(for: tabB).grants, [:])
    }
}
