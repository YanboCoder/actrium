import ActriumCore
import Foundation
import XCTest
@testable import Actrium

@MainActor
final class ActrOpenRecoveryTests: XCTestCase {
    func testGuestStorageEncryptionErrorsUseTheStorageFailureTab() {
        XCTAssertEqual(ActrOpenFailure(GuestStorageKeyError.missing), .storageFailed)
        XCTAssertEqual(ActrOpenFailure(GuestLocalStorageError.DatabaseUnlockFailed(message: "Wrong key")), .storageFailed)
        XCTAssertEqual(ActrOpenFailure(GuestLocalStorageError.EncryptionUnavailable(message: "Unavailable")), .storageFailed)
    }

    func testMissingInstanceFromHistoryUsesItsOwnErrorTab() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let store = MockActrServiceInstanceStore(storeURL: root.appendingPathComponent("instances.json"))
        let view = BrowserViewModel(serviceInstanceStore: store, saveBrowserSession: { _, _ in })
        let history = view.openSystemTab(.history)
        let address = try XCTUnwrap(ActrInstanceAddress.instanceURL(actrId: "abcdef012345"))

        view.openURLInNewTab(address)

        XCTAssertNotEqual(view.currentTabId, history.id)
        XCTAssertEqual(view.tabs.first { $0.id == history.id }?.systemTabType, .history)
        XCTAssertEqual(view.currentTab?.url, address)
        XCTAssertEqual(view.currentTab?.actrOpenFailure, .instanceNotFound)
    }

    func testInstanceWithMissingArchiveShowsRetryableErrorInItsOwnTab() async throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let store = MockActrServiceInstanceStore(storeURL: root.appendingPathComponent("instances.json"))
        let instance = try await store.serviceCreate(
            packagePath: root.appendingPathComponent("missing.actr").path,
            packageDigest: String(repeating: "a", count: 64),
            displayName: "Preview",
            idempotencyKey: UUID().uuidString
        )
        let address = try XCTUnwrap(ActrInstanceAddress.instanceURL(actrId: instance.actrId))
        let view = BrowserViewModel(serviceInstanceStore: store, saveBrowserSession: { _, _ in })
        let source = view.openSystemTab(.bookmarks)

        try await ActrPackageCache.$rootOverrideForTesting.withValue(root.appendingPathComponent("cache")) {
            view.openURLInNewTab(address)
            let originalTarget = try XCTUnwrap(view.currentTabId)
            XCTAssertNotEqual(originalTarget, source.id)
            view.switchToTab(id: source.id)
            let deadline = ContinuousClock.now + .seconds(2)
            while view.tabs.first(where: { $0.id == originalTarget })?.actrOpenFailure == nil,
                  ContinuousClock.now < deadline {
                try await Task.sleep(for: .milliseconds(10))
            }
            let failed = try XCTUnwrap(view.tabs.first { $0.id == originalTarget })
            XCTAssertEqual(failed.actrOpenFailure, .packageNotFound)
            XCTAssertEqual(BrowserDataRepository.sessionAddress(for: failed), address)
            XCTAssertEqual(view.currentTabId, source.id)
        }
    }

    func testSessionRestoresMissingPackageWithoutForgettingItsAddress() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let file = root.appendingPathComponent("preview.actr")
        let address = try XCTUnwrap(ActriumAppURLScheme.appURL(filePath: file.path))
        let id = UUID()
        var savedAddresses: [URL] = []
        let view = BrowserViewModel(saveBrowserSession: { tabs, _ in
            savedAddresses = tabs.compactMap(BrowserDataRepository.sessionAddress(for:))
        })

        view.restoreSessionIfNeeded {
            .init(tabs: [.init(id: id, title: "Preview", address: address.absoluteString)], activeTabIndex: 0)
        }

        XCTAssertEqual(view.currentTab?.id, id)
        XCTAssertEqual(view.currentTab?.title, "Preview")
        XCTAssertEqual(view.currentTab?.actrOpenFailure, .packageNotFound)
        XCTAssertEqual(savedAddresses, [address])
        view.reloadCurrentTab()
        XCTAssertEqual(view.currentTab?.url, address)
        XCTAssertEqual(savedAddresses, [address])
    }

    func testRevokedRealmSignerShowsErrorInEveryAffectedWindow() throws {
        let suite = "actr-open-recovery-\(UUID())"
        let preferences = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let address = try XCTUnwrap(URL(string: "actr://realm.example/echo"))
        let windows = (0..<3).map { _ in
            BrowserViewModel(realmPreferences: preferences, saveBrowserSession: { _, _ in })
        }
        for (index, window) in windows.enumerated() {
            window.tabs[0].url = address
            window.tabs[0].systemTabType = nil
            window.tabs[0].guestScript = "running"
            window.tabs[0].realmProfileSigner = ("echo@realm.example", index == 2 ? "kept" : "revoked")
        }
        NotificationCenter.default.post(
            name: AppProfileStore.didUpdateAuthorityKeys,
            object: preferences,
            userInfo: ["domain": "realm.example", "signingKeyIds": ["kept"]]
        )

        for window in windows.prefix(2) {
            XCTAssertNil(window.currentTab?.guestScript)
            XCTAssertEqual(window.currentTab?.actrOpenFailure, .realmUnverified)
            XCTAssertEqual(window.currentTab.flatMap(BrowserDataRepository.sessionAddress(for:)), address)
        }
        XCTAssertEqual(windows[2].currentTab?.guestScript, "running")
        XCTAssertNil(windows[2].currentTab?.actrOpenFailure)
    }
}
