import XCTest
@testable import Actrium

final class RuntimeViewStateTests: XCTestCase {
    func testPersistedTabDecodesLegacySessionWithoutScrollOffsets() throws {
        let id = UUID()
        let json = """
        [{
          "id": "\(id.uuidString)",
          "title": "Legacy tab",
          "hasUnreadMessage": false,
          "isBookmarked": false,
          "status": "unknown"
        }]
        """

        let tabs = try JSONDecoder().decode([PersistedTab].self, from: Data(json.utf8))

        XCTAssertEqual(tabs.count, 1)
        XCTAssertEqual(tabs[0].id, id)
        XCTAssertNil(tabs[0].scrollOffsets)
    }

    func testPersistedTabRoundTripsScrollOffsets() throws {
        let offsets = ["scroll:main": TabScrollOffset(x: 4, y: 180)]
        let tab = Tab(title: "Recovered tab", scrollOffsets: offsets)

        let data = try JSONEncoder().encode(PersistedTab(from: tab))
        let decoded = try JSONDecoder().decode(PersistedTab.self, from: data)

        XCTAssertEqual(decoded.scrollOffsets, offsets)
    }

    func testViewStatePayloadFiltersInvalidContainersAndOffsets() {
        let id = UUID()
        let offsets: NSDictionary = [
            "stable": NSDictionary(dictionary: ["x": 12.5, "y": -8]),
            "": NSDictionary(dictionary: ["x": 1, "y": 2]),
            "nan": NSDictionary(dictionary: ["x": Double.nan, "y": 0]),
            "infinite": NSDictionary(dictionary: ["x": Double.infinity, "y": 0]),
            "missing-y": NSDictionary(dictionary: ["x": 1]),
            "wrong-shape": "invalid",
        ]
        let options: NSDictionary = [
            RuntimeBridgeContract.tabId: id.uuidString,
            RuntimeBridgeContract.scrollOffsets: offsets,
        ]

        let payload = RuntimeTabMutationContract.viewState(from: options)

        XCTAssertEqual(payload?.tabId, id)
        XCTAssertEqual(
            payload?.scrollOffsets,
            ["stable": TabScrollOffset(x: 12.5, y: -8)]
        )
    }

    func testRootIdentityIncludesCanonicalRuntimeFingerprint() {
        let tabId = UUID()
        let first = SingleTabRootIdentity(
            tabId: tabId, runtimeFingerprint: "script.first", rebuildGeneration: 0
        )
        let replacement = SingleTabRootIdentity(
            tabId: tabId, runtimeFingerprint: "script.replacement", rebuildGeneration: 0
        )

        XCTAssertNotEqual(first, replacement)
        XCTAssertEqual(first, SingleTabRootIdentity(
            tabId: tabId, runtimeFingerprint: "script.first", rebuildGeneration: 0
        ))
    }

    func testSameFingerprintKeepsRootIdentityAcrossGuestSessions() {
        let tabId = UUID()
        let original = Tab(
            id: tabId, title: "Realm A", appId: "realm.a", unifiedScript: "shared script", reloadNonce: 3
        )
        let replacement = Tab(
            id: tabId, title: "Realm B", appId: "realm.b", unifiedScript: "shared script", reloadNonce: 4
        )
        let fingerprint = RuntimeInstancePool.canonicalFingerprint(original.runtimeFingerprint)

        XCTAssertEqual(fingerprint, RuntimeInstancePool.canonicalFingerprint(replacement.runtimeFingerprint))
        XCTAssertEqual(
            SingleTabRootIdentity(tabId: tabId, runtimeFingerprint: fingerprint, rebuildGeneration: 0),
            SingleTabRootIdentity(
                tabId: tabId,
                runtimeFingerprint: RuntimeInstancePool.canonicalFingerprint(replacement.runtimeFingerprint),
                rebuildGeneration: 0
            )
        )
    }

    func testViewStatePayloadRejectsInvalidTabID() {
        let options: NSDictionary = [
            RuntimeBridgeContract.tabId: "not-a-uuid",
            RuntimeBridgeContract.scrollOffsets: NSDictionary(),
        ]

        XCTAssertNil(RuntimeTabMutationContract.viewState(from: options))
    }
}
