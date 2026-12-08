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

    @MainActor
    func testPermissionAnswerCannotCrossGuestReplacement() {
        let original = Tab(
            title: "Original", permissions: ["host:file-import"], reloadNonce: 4
        )
        let replaced = Tab(
            id: original.id, title: "Replacement", permissions: ["host:file-import"], reloadNonce: 5
        )

        XCTAssertTrue(BrowserViewModel.isCapabilityPermissionRequestValid(
            tab: original, expectedReloadNonce: 4, capability: "host:file-import.pick"
        ))
        XCTAssertFalse(BrowserViewModel.isCapabilityPermissionRequestValid(
            tab: replaced, expectedReloadNonce: 4, capability: "host:file-import.pick"
        ))
        XCTAssertFalse(BrowserViewModel.isCapabilityPermissionRequestValid(
            tab: original, expectedReloadNonce: 4, capability: "host:clipboard.write"
        ))
        XCTAssertFalse(BrowserViewModel.isCapabilityPermissionRequestValid(
            tab: nil, expectedReloadNonce: 4, capability: "host:file-import.pick"
        ))
    }

    @MainActor
    func testSessionLookupFindsOwningWindowViewModel() {
        let tabId = UUID()
        let firstWindow = BrowserViewModel()
        firstWindow.tabs = [Tab(id: tabId, title: "First window", reloadNonce: 3)]
        let secondWindow = BrowserViewModel()
        secondWindow.tabs = []

        XCTAssertTrue(BrowserViewModel.active === secondWindow)
        XCTAssertTrue(
            BrowserViewModel.instance(containingTabId: tabId, reloadNonce: 3) === firstWindow
        )
        XCTAssertNil(BrowserViewModel.instance(containingTabId: tabId, reloadNonce: 2))
        withExtendedLifetime((firstWindow, secondWindow)) {}
    }
}
