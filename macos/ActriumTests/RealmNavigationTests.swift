import ActriumCore
import AppKit
import CryptoKit
import Foundation
import WebKit
import XCTest

@testable import Actrium

final class RealmNavigationTests: XCTestCase {
    private let realmName = "echo@realm.example"
    private let realmURI = "actr://realm.example/echo"

    private let realmTrustDirectory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    deinit {
        try? FileManager.default.removeItem(at: realmTrustDirectory)
    }

    @MainActor
    func testMalformedRealmLinkShowsHostErrorInTheTargetTab() throws {
        let view = BrowserViewModel(saveBrowserSession: { _, _ in })
        let tabId = try XCTUnwrap(view.currentTabId)
        let input = "actr://realm.example"
        view.navigateCurrentTab(to: input, fromAddressBar: true)

        let failed = try XCTUnwrap(view.tabs.first { $0.id == tabId })
        XCTAssertEqual(view.currentTabId, tabId)
        XCTAssertEqual(failed.url?.absoluteString, input)
        XCTAssertEqual(failed.actrOpenFailure, .invalidLink)
        XCTAssertEqual(failed.contentType, .reactNative(bundleFingerprint: "system.actr-error"))
        XCTAssertNil(failed.unifiedScript)
        XCTAssertNil(failed.guestEntry)

        view.navigateCurrentTab(to: "https://example.org/")
        let replaced = try XCTUnwrap(view.tabs.first { $0.id == tabId })
        XCTAssertNil(replaced.actrOpenFailure)
        XCTAssertEqual(replaced.contentType, .web(url: try XCTUnwrap(URL(string: "https://example.org/"))))
    }

    @MainActor
    func testRealmDiscoveryFailureStaysInTheOriginatingTab() async throws {
        let fetch = NavigationGate()
        defer { fetch.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { _, _ in
                await fetch.wait()
                throw URLError(.notConnectedToInternet)
            },
            saveBrowserSession: { _, _ in }
        )
        let origin = try XCTUnwrap(view.currentTabId)
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { fetch.waiting }
        let other = view.addNewTab(focusAddressBar: false).id

        fetch.release()
        try await waitUntil { view.tabs.first { $0.id == origin }?.actrOpenFailure == .downloadFailed }
        XCTAssertEqual(view.currentTabId, other)
        XCTAssertNil(view.tabs.first { $0.id == other }?.actrOpenFailure)
    }

    @MainActor
    func testMissingLocalPackageShowsHostErrorWithoutGuestContent() throws {
        let view = BrowserViewModel(saveBrowserSession: { _, _ in })
        let missing = realmTrustDirectory.appendingPathComponent("missing.actr")
        XCTAssertNil(view.importACTRPackage(from: missing))

        let failed = try XCTUnwrap(view.currentTab)
        XCTAssertEqual(failed.url, missing.standardizedFileURL)
        XCTAssertEqual(failed.actrOpenFailure, .packageNotFound)
        XCTAssertEqual(failed.contentType, .reactNative(bundleFingerprint: "system.actr-error"))
        XCTAssertNil(failed.unifiedScript)
    }

    @MainActor
    func testReopeningRealmAfterLeavingItShowsDiscoveryFailure() async throws {
        let directory = realmTrustDirectory.appendingPathComponent("reopen", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let fixture = try makeFrontArchive(in: directory)
        let frontDigest = try digest(Data(contentsOf: fixture.archive))
        var documents = try discoveryDocuments(membership: "open", frontDigest: frontDigest)
        documents["https://publisher.example/.well-known/actr"] = try publisherDescriptor(
            keyId: fixture.keyId, publicKey: fixture.publicKey
        )
        var offline = false
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(), realmTrustDirectory: realmTrustDirectory,
            appRepository: AppRepository(database: DatabaseManager(path: ":memory:")),
            guestStorageDatabase: GuestStorageDatabase(database: GuestLocalStorage(path: ":memory:")),
            fetchRealmDocument: { url, _ in
                if offline { throw URLError(.notConnectedToInternet) }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            joinOpenRealm: { _ in }, downloadArchive: { _ in fixture.archive },
            saveBrowserSession: { _, _ in }
        )
        let tabId = try XCTUnwrap(view.currentTabId)
        defer { RealmServiceBindings.shared.remove(tabId) }
        ActrPackageCache.$rootOverrideForTesting.withValue(directory.appendingPathComponent("cache")) {
            ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(directory) {
                view.navigateCurrentTab(to: realmURI)
            }
        }
        try await waitUntil { view.currentTab?.unifiedScript == fixture.script }

        offline = true
        view.navigateCurrentTab(to: "https://other.example/")
        XCTAssertEqual(view.currentTab?.url?.host, "other.example")
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { view.currentTab?.actrOpenFailure == .downloadFailed }
        XCTAssertEqual(view.currentTabId, tabId)
        XCTAssertEqual(view.currentTab?.url?.absoluteString, realmURI)
    }

    @MainActor
    func testBadDirectDownloadIsNotMemoizedAndOldBadMappingCanBeRetried() async throws {
        let directory = realmTrustDirectory.appendingPathComponent("direct", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let fixture = try makeFrontArchive(in: directory)
        let bad = directory.appendingPathComponent("bad.actr")
        let badBytes = Data("Not an ACTR archive".utf8)
        try badBytes.write(to: bad)
        let goodDigest = try digest(Data(contentsOf: fixture.archive))
        let link = try XCTUnwrap(URL(string: "https://publisher.example/download.actr"))
        try JSONSerialization.data(withJSONObject: [["public_key": fixture.publicKey.base64EncodedString()]])
            .write(to: directory.appendingPathComponent("trusted-keys.json"))
        var downloads = 0
        let view = BrowserViewModel(
            appRepository: AppRepository(database: DatabaseManager(path: ":memory:")),
            downloadArchive: { _ in
                downloads += 1
                return downloads == 1 ? bad : fixture.archive
            },
            saveBrowserSession: { _, _ in }
        )

        try await ActrPackageCache.$rootOverrideForTesting.withValue(directory.appendingPathComponent("cache")) {
            try await ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(directory) {
                view.navigateCurrentTab(to: link.absoluteString)
                view.confirmPendingPackageDownload()
                try await waitUntil { view.currentTab?.actrOpenFailure != nil }
                XCTAssertNil(ActrPackageCache.cachedDigest(forDownloadURL: link))
                let failedId = try XCTUnwrap(view.currentTabId)

                ActrPackageCache.rememberDownloadURL(link, digest: digest(badBytes))
                view.reloadCurrentTab()
                XCTAssertEqual(view.pendingPackageDownload?.url, link)
                XCTAssertNil(ActrPackageCache.cachedDigest(forDownloadURL: link))
                XCTAssertEqual(downloads, 1)

                view.confirmPendingPackageDownload()
                try await waitUntil { view.currentTab?.unifiedScript == fixture.script }
                XCTAssertEqual(view.currentTabId, failedId)
                XCTAssertEqual(ActrPackageCache.cachedDigest(forDownloadURL: link), goodDigest)
                XCTAssertEqual(downloads, 2)
            }
        }
    }

    @MainActor
    func testBackgroundDownloadFailurePreservesTheSourceAndReusesItsErrorTabOnRetry() async throws {
        let gate = NavigationGate()
        defer { gate.release() }
        let source = try XCTUnwrap(URL(string: "https://example.org/source"))
        let package = try XCTUnwrap(URL(string: "https://example.org/\(UUID().uuidString).actr"))
        var attempts = 0
        let view = BrowserViewModel(
            downloadArchive: { _ in
                attempts += 1
                if attempts == 1 { await gate.wait() }
                throw URLError(.notConnectedToInternet)
            },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: source.absoluteString)
        let origin = try XCTUnwrap(view.currentTabId)
        let foreground = view.addNewTab(focusAddressBar: false).id
        view.switchToTab(id: origin)
        view.navigateCurrentTab(to: package.absoluteString)
        view.confirmPendingPackageDownload()
        try await waitUntil { gate.waiting }
        view.switchToTab(id: foreground)
        gate.release()

        try await waitUntil { view.tabs.contains { $0.url == package && $0.actrOpenFailure == .downloadFailed } }
        let errorTab = try XCTUnwrap(view.tabs.first { $0.url == package })
        XCTAssertNotEqual(errorTab.id, origin)
        XCTAssertEqual(view.tabs.first { $0.id == origin }?.url, source)
        XCTAssertEqual(view.currentTabId, foreground)
        let tabIds = view.tabs.map(\.id)

        view.switchToTab(id: errorTab.id)
        view.reloadCurrentTab()
        view.confirmPendingPackageDownload()
        XCTAssertNotNil(view.currentTab?.actrOpenRetryId)
        view.switchToTab(id: foreground)
        try await waitUntil { view.tabs.first { $0.id == errorTab.id }?.actrOpenRetryId == nil }
        XCTAssertEqual(attempts, 2)
        XCTAssertEqual(view.tabs.map(\.id), tabIds)
        XCTAssertEqual(view.currentTabId, foreground)
        XCTAssertEqual(view.tabs.first { $0.id == errorTab.id }?.actrOpenFailure, .downloadFailed)
    }

    @MainActor
    func testFirstPackageDownloadCanFinishWithoutTakingFocus() async throws {
        let directory = realmTrustDirectory.appendingPathComponent("background-package", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let fixture = try makeFrontArchive(in: directory)
        let link = try XCTUnwrap(URL(string: "https://publisher.example/background.actr"))
        try JSONSerialization.data(withJSONObject: [["public_key": fixture.publicKey.base64EncodedString()]])
            .write(to: directory.appendingPathComponent("trusted-keys.json"))
        let gate = NavigationGate()
        defer { gate.release() }
        let view = BrowserViewModel(
            appRepository: AppRepository(database: DatabaseManager(path: ":memory:")),
            downloadArchive: { _ in
                await gate.wait()
                return fixture.archive
            },
            saveBrowserSession: { _, _ in }
        )
        let origin = try XCTUnwrap(view.currentTabId)
        let foreground = view.addNewTab(focusAddressBar: false).id
        view.switchToTab(id: origin)

        try await ActrPackageCache.$rootOverrideForTesting.withValue(directory.appendingPathComponent("cache")) {
            try await ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(directory) {
                view.navigateCurrentTab(to: link.absoluteString)
                view.confirmPendingPackageDownload()
                try await waitUntil { gate.waiting }
                view.switchToTab(id: foreground)
                gate.release()
                try await waitUntil { view.tabs.contains { $0.unifiedScript == fixture.script } }
                let package = try XCTUnwrap(view.tabs.first { $0.unifiedScript == fixture.script })
                XCTAssertNotEqual(package.id, origin)
                XCTAssertEqual(view.currentTabId, foreground)
                XCTAssertNil(view.pendingInstanceCreation)
                view.switchToTab(id: package.id)
                XCTAssertEqual(view.pendingInstanceCreation?.tabId, package.id)
                view.actriumMode = .overview
                XCTAssertNil(view.pendingInstanceCreation)
            }
        }
    }

    @MainActor
    func testRealmRetryClearsOnlyItsOwnProgressWhenSuperseded() async throws {
        let firstGate = NavigationGate()
        let secondGate = NavigationGate()
        defer {
            firstGate.release()
            secondGate.release()
        }
        let address = try XCTUnwrap(URL(string: realmURI))
        var requests = 0
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { _, _ in
                requests += 1
                if requests == 2 { await firstGate.wait() }
                if requests == 3 { await secondGate.wait() }
                throw URLError(.notConnectedToInternet)
            },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: address.absoluteString)
        try await waitUntil { view.currentTab?.actrOpenFailure == .downloadFailed }

        view.reloadCurrentTab()
        try await waitUntil { firstGate.waiting }
        let firstRetry = try XCTUnwrap(view.currentTab?.actrOpenRetryId)
        XCTAssertEqual(view.currentTab?.actrOpenFailure, .downloadFailed)
        view.reloadCurrentTab()
        let secondRetry = try XCTUnwrap(view.currentTab?.actrOpenRetryId)
        XCTAssertNotEqual(firstRetry, secondRetry)
        try await waitUntil { secondGate.waiting }
        XCTAssertEqual(view.currentTab?.actrOpenRetryId, secondRetry)
        secondGate.release()
        try await waitUntil { view.currentTab?.actrOpenRetryId == nil }
        XCTAssertEqual(view.currentTab?.actrOpenFailure, .downloadFailed)
    }

    @MainActor
    func testSubmittingSameLocalInstanceWhileRecoveringKeepsThePendingLoad() async throws {
        let fixture = try await makeLocalInstanceFixture()
        let address = fixture.address
        let gate = NavigationGate()
        defer { gate.release() }
        var recoveryCalls = 0
        var visits: [URL] = []
        let view = BrowserViewModel(
            appRepository: AppRepository(database: DatabaseManager(path: ":memory:")),
            serviceInstanceStore: GatedInstanceStore(store: fixture.store) {
                recoveryCalls += 1
                await gate.wait()
            },
            historyVisitRecorder: { tab in
                if let url = tab.url { visits.append(url) }
            },
            saveBrowserSession: { _, _ in }
        )

        try await ActrPackageCache.$rootOverrideForTesting.withValue(fixture.cache) {
            try await ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(fixture.trust) {
                view.navigateCurrentTab(to: address.absoluteString, fromAddressBar: true)
                let tabId = try XCTUnwrap(view.currentTabId)
                try await waitUntil { gate.waiting }
                view.navigateCurrentTab(to: address.absoluteString, fromAddressBar: true)
                XCTAssertTrue(visits.isEmpty)
                gate.release()
                try await waitUntil { view.currentTab?.unifiedScript == fixture.script }
                XCTAssertEqual(view.currentTabId, tabId)
                XCTAssertEqual(view.currentTab?.url, address)
                XCTAssertEqual(recoveryCalls, 1)
                XCTAssertEqual(visits, [address])
            }
        }
    }

    @MainActor
    func testPreopenedDestinationRecoversNewInstanceAndRecordsTheOpenOnce() async throws {
        let store = MockActrServiceInstanceStore(storeURL: realmTrustDirectory.appendingPathComponent("transfer-instances.json"))
        var destinationVisits: [URL] = []
        let destination = MockActrServiceInstanceStore.$sharedOverrideForTesting.withValue(store) {
            BrowserViewModel(
                appRepository: AppRepository(database: DatabaseManager(path: ":memory:")),
                historyVisitRecorder: { tab in
                    if let url = tab.url { destinationVisits.append(url) }
                },
                saveBrowserSession: { _, _ in }
            )
        }
        let fixture = try await makeLocalInstanceFixture(instanceStore: store)
        let sourceGate = NavigationGate()
        defer { sourceGate.release() }
        var sourceVisits: [Tab] = []
        let source = BrowserViewModel(
            serviceInstanceStore: GatedInstanceStore(store: fixture.store) { await sourceGate.wait() },
            historyVisitRecorder: { sourceVisits.append($0) },
            saveBrowserSession: { _, _ in }
        )
        source.tabs[0].url = fixture.address
        source.tabs[0].actrOpenFailure = .packageNotFound

        try await ActrPackageCache.$rootOverrideForTesting.withValue(fixture.cache) {
            try await ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(fixture.trust) {
                source.navigateCurrentTab(to: fixture.address.absoluteString, fromAddressBar: true)
                let sourceId = try XCTUnwrap(source.currentTabId)
                let previousSelection = try XCTUnwrap(destination.currentTabId)
                try await waitUntil { sourceGate.waiting }

                XCTAssertTrue(TabWindowTransfer.moveTab(
                    sourceId, from: source, to: destination, at: destination.tabs.count, groupId: nil
                ))
                let movedId = try XCTUnwrap(destination.currentTabId)
                XCTAssertNotNil(destination.currentTab?.actrOpenRetryId)
                destination.switchToTab(id: previousSelection)
                XCTAssertTrue(destinationVisits.isEmpty)
                sourceGate.release()

                try await waitUntil {
                    destination.tabs.first { $0.id == movedId }?.unifiedScript == fixture.script
                }
                XCTAssertEqual(destination.tabs.first { $0.id == movedId }?.url, fixture.address)
                XCTAssertEqual(destination.currentTabId, previousSelection)
                XCTAssertTrue(source.tabs.isEmpty)
                XCTAssertTrue(sourceVisits.isEmpty)
                XCTAssertEqual(destinationVisits, [fixture.address])
            }
        }
    }

    @MainActor
    private func makeLocalInstanceFixture(instanceStore: MockActrServiceInstanceStore? = nil) async throws -> (
        address: URL, script: String, cache: URL, trust: URL, store: MockActrServiceInstanceStore
    ) {
        let directory = realmTrustDirectory.appendingPathComponent("recover-local", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let fixture = try makeFrontArchive(in: directory)
        let packageDigest = try digest(Data(contentsOf: fixture.archive))
        let cache = directory.appendingPathComponent("cache")
        try JSONSerialization.data(withJSONObject: [["public_key": fixture.publicKey.base64EncodedString()]])
            .write(to: directory.appendingPathComponent("trusted-keys.json"))
        let store = instanceStore ?? MockActrServiceInstanceStore(storeURL: directory.appendingPathComponent("instances.json"))
        let instance = try await store.serviceCreate(
            packagePath: fixture.archive.path, packageDigest: packageDigest,
            displayName: "Recovered", idempotencyKey: UUID().uuidString
        )
        let address = try XCTUnwrap(ActrInstanceAddress.instanceURL(actrId: instance.actrId))
        try ActrPackageCache.$rootOverrideForTesting.withValue(cache) {
            _ = try ActrPackageCache.installArchive(at: fixture.archive, digest: packageDigest)
        }
        return (address, fixture.script, cache, directory, store)
    }

    @MainActor
    func testOfflineRestoredRealmKeepsItsSavedAddress() async throws {
        let preferences = try makePreferences()
        preferences.set([realmName], forKey: "actr.redeemedRealms")
        let restoredId = UUID()
        var savedTab: Tab?
        let view = BrowserViewModel(
            realmPreferences: preferences, realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { _, _ in throw URLError(.notConnectedToInternet) },
            saveBrowserSession: { tabs, _ in savedTab = tabs.first { $0.id == restoredId } }
        )
        view.restoreSessionIfNeeded {
            .init(tabs: [.init(id: restoredId, title: "Echo", address: realmURI)], activeTabIndex: 0)
        }
        try await waitUntil { savedTab?.actrOpenFailure == .downloadFailed }
        let failedTab = try XCTUnwrap(savedTab)
        XCTAssertEqual(BrowserDataRepository.sessionAddress(for: failedTab)?.absoluteString, realmURI)
        XCTAssertEqual(view.currentTabId, restoredId)
    }

    @MainActor
    func testBackgroundInviteSurvivesThePreviousWebPageChangingURL() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        defer { profile.release() }
        view.navigateCurrentTab(to: "https://old.example/start")
        let origin = try XCTUnwrap(view.currentTabId)
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }
        let other = view.addNewTab(focusAddressBar: false).id
        let redirected = try XCTUnwrap(URL(string: "https://old.example/redirect"))
        view.updateTabURL(for: origin, url: redirected)
        XCTAssertEqual(view.tabs.first { $0.id == origin }?.url, redirected)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: origin) != nil }
        XCTAssertEqual(view.currentTabId, other)
        XCTAssertNil(view.pendingInviteRedeem)
        view.switchToTab(id: origin)
        let invite = try XCTUnwrap(view.pendingInviteRedeem)
        XCTAssertEqual(invite.uri, realmURI)
        XCTAssertEqual(invite.tabId, origin)
        view.cancelInviteRedeem(invite)
        view.switchToTab(id: other)
        view.switchToTab(id: origin)
        XCTAssertNil(view.pendingInviteRedeem)
    }

    @MainActor
    func testExplicitNavigationSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            view.navigateCurrentTab(to: "https://new.example/")
        }
    }

    @MainActor
    func testUserClickOnMainFrameWebLinkSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            let holder = WebViewHolder()
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
                styleMask: .borderless, backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = holder.webView
            defer { window.close() }
            await loadWebLink(in: holder)
            let linkActivated = expectation(description: "WebKit allowed a user-activated main-frame link")
            holder.onUserInitiatedMainFrameNavigation = {
                view.webTabDidActivateLink(tabId)
                linkActivated.fulfill()
            }

            let click = NSPoint(x: 20, y: 140)
            let timestamp = ProcessInfo.processInfo.systemUptime
            let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
            ))
            let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
            ))
            holder.webView.mouseDown(with: mouseDown)
            holder.webView.mouseUp(with: mouseUp)
            await fulfillment(of: [linkActivated], timeout: 5)
        }
    }

    @MainActor
    func testScriptedMainFrameWebLinkKeepsAPendingRealmLoad() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        await loadWebLink(in: holder)
        let navigationFinished = expectation(description: "The scripted link navigated in the WebView")
        holder.onNavigationFinished = { _, url in
            guard let url, url.absoluteString == "about:blank?next" else { return }
            view.updateTabURL(for: tabId, url: url)
            navigationFinished.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A scripted link was reported as a user click")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        _ = try await holder.webView.evaluateJavaScript("setTimeout(() => document.querySelector('a').click(), 0); void 0")
        await fulfillment(of: [navigationFinished], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testClosingWindowInvalidatesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            view.invalidateRealmNavigationForWindowClose()
        }
    }

    @MainActor
    func testBackFromACompletedBlankPageRestoresTheWebURL() throws {
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://page.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let blank = try XCTUnwrap(URL(string: "about:blank"))
        view.updateTabURL(for: tabId, url: blank)
        XCTAssertEqual(view.tabs.first { $0.id == tabId }?.url, blank)
        // A completed blank navigation classifies the tab as empty, but its
        // webview still owns it: the URL WebKit reports when the user goes
        // Back must land, or the tab stays blank forever.
        let restored = try XCTUnwrap(URL(string: "https://page.example/"))
        view.updateTabURL(for: tabId, url: restored)
        XCTAssertEqual(view.tabs.first { $0.id == tabId }?.url, restored)
    }

    @MainActor
    func testSystemPageTabRejectsLateWebURLUpdates() throws {
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://page.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        view.navigateCurrentTab(to: "about:history")
        let late = try XCTUnwrap(URL(string: "https://page.example/late"))
        view.updateTabURL(for: tabId, url: late)
        XCTAssertEqual(view.tabs.first { $0.id == tabId }?.url?.absoluteString, "about:history")
    }

    @MainActor
    func testScriptedHistoryTraversalKeepsAPendingRealmLoad() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        for page in ["first", "second"] {
            let ready = expectation(description: "Page \(page) finished loading")
            holder.onNavigationFinished = { _, _ in ready.fulfill() }
            holder.webView.load(URLRequest(url: try XCTUnwrap(URL(string: "about:blank?\(page)"))))
            await fulfillment(of: [ready], timeout: 5)
        }
        let traversedBack = expectation(description: "The scripted traversal went back")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?first" else { return }
            traversedBack.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A scripted history traversal was reported as a user gesture")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        _ = try await holder.webView.evaluateJavaScript("history.back(); void 0")
        await fulfillment(of: [traversedBack], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testBlankPageToolbarBackSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            // A completed blank navigation classifies the tab as .empty, but
            // it still owns its webview: toolbar Back calls goBack(), which
            // cancels the pending load through webTabDidActivateLink.
            view.updateTabURL(for: tabId, url: try XCTUnwrap(URL(string: "about:blank")))
            XCTAssertEqual(view.tabs.first { $0.id == tabId }?.contentType, .empty)
            view.webTabDidActivateLink(tabId)
        }
    }

    @MainActor
    func testUserFormSubmissionSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            let holder = WebViewHolder()
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
                styleMask: .borderless, backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = holder.webView
            defer { window.close() }
            let pageReady = expectation(description: "The form page finished loading")
            holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
            holder.webView.loadHTMLString("""
                <form action="about:blank" method="get">
                <input type="hidden" name="q" value="user">
                <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
                </form>
                """, baseURL: nil)
            await fulfillment(of: [pageReady], timeout: 15)
            holder.onNavigationFinished = nil
            let submitted = expectation(description: "WebKit allowed the user form submission")
            holder.onUserInitiatedMainFrameNavigation = {
                view.webTabDidActivateLink(tabId)
                submitted.fulfill()
            }
            // Click the submit button with real mouse events so the page
            // reports a trusted submit. View coordinates put the button,
            // pinned to the top of the page, near the top of the view.
            let click = NSPoint(x: 120, y: 120)
            let timestamp = ProcessInfo.processInfo.systemUptime
            let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
            ))
            let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
            ))
            holder.webView.mouseDown(with: mouseDown)
            holder.webView.mouseUp(with: mouseUp)
            await fulfillment(of: [submitted], timeout: 5)
        }
    }

    @MainActor
    func testNamedTargetFormSubmissionSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            let holder = WebViewHolder()
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
                styleMask: .borderless, backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = holder.webView
            defer { window.close() }
            let pageReady = expectation(description: "The named-target form page finished loading")
            holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
            // A named target may resolve to this main frame itself. Filtering
            // out every non-keyword target would miss this real submission.
            holder.webView.loadHTMLString("""
                <script>window.name = "main-form"</script>
                <form action="about:blank" method="get" target="main-form">
                <input type="hidden" name="q" value="named">
                <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
                </form>
                """, baseURL: nil)
            await fulfillment(of: [pageReady], timeout: 15)
            holder.onNavigationFinished = nil
            let submitted = expectation(description: "WebKit allowed the named-target submission")
            holder.onUserInitiatedMainFrameNavigation = {
                view.webTabDidActivateLink(tabId)
                submitted.fulfill()
            }
            let click = NSPoint(x: 120, y: 120)
            let timestamp = ProcessInfo.processInfo.systemUptime
            let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
            ))
            let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
            ))
            holder.webView.mouseDown(with: mouseDown)
            holder.webView.mouseUp(with: mouseUp)
            await fulfillment(of: [submitted], timeout: 5)
        }
    }

    @MainActor
    func testKeyboardFormSubmissionSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            let holder = WebViewHolder()
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
                styleMask: .borderless, backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = holder.webView
            defer { window.close() }
            let pageReady = expectation(description: "The form page finished loading")
            holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
            holder.webView.loadHTMLString("""
                <form id="keyboard" action="about:blank" method="get">
                <input type="hidden" name="q" value="keyboard">
                </form>
                <input type="text" form="keyboard" autofocus>
                """, baseURL: nil)
            await fulfillment(of: [pageReady], timeout: 15)
            holder.onNavigationFinished = nil
            let submitted = expectation(description: "WebKit allowed the keyboard form submission")
            holder.onUserInitiatedMainFrameNavigation = {
                view.webTabDidActivateLink(tabId)
                submitted.fulfill()
            }
            // Return in the focused field is a trusted activation and submits
            // the form implicitly.
            let timestamp = ProcessInfo.processInfo.systemUptime
            let keyDown = try XCTUnwrap(NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil,
                characters: "\r", charactersIgnoringModifiers: "\r",
                isARepeat: false, keyCode: 36
            ))
            let keyUp = try XCTUnwrap(NSEvent.keyEvent(
                with: .keyUp, location: .zero, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil,
                characters: "\r", charactersIgnoringModifiers: "\r",
                isARepeat: false, keyCode: 36
            ))
            holder.webView.keyDown(with: keyDown)
            holder.webView.keyUp(with: keyUp)
            await fulfillment(of: [submitted], timeout: 5)
        }
    }

    @MainActor
    func testShadowDOMFormSubmissionSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            let holder = WebViewHolder()
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
                styleMask: .borderless, backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = holder.webView
            defer { window.close() }
            let pageReady = expectation(description: "The shadow form page finished loading")
            holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
            // The submit event does not cross the shadow boundary. The root
            // deliberately stops propagation too, which must not cancel the
            // form's default submission or hide it from our capture listener.
            holder.webView.loadHTMLString("""
                <div id="host"></div>
                <script>
                const root = document.getElementById("host").attachShadow({mode: "open"});
                root.addEventListener("submit", event => event.stopPropagation(), true);
                root.innerHTML =
                    `<form action="about:blank" method="get">
                     <input type="hidden" name="q" value="shadow">
                     <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
                     </form>`;
                </script>
                """, baseURL: nil)
            await fulfillment(of: [pageReady], timeout: 15)
            holder.onNavigationFinished = nil
            let submitted = expectation(description: "WebKit allowed the shadow form submission")
            holder.onUserInitiatedMainFrameNavigation = {
                view.webTabDidActivateLink(tabId)
                submitted.fulfill()
            }
            let click = NSPoint(x: 120, y: 120)
            let timestamp = ProcessInfo.processInfo.systemUptime
            let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
            ))
            let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
            ))
            holder.webView.mouseDown(with: mouseDown)
            holder.webView.mouseUp(with: mouseUp)
            await fulfillment(of: [submitted], timeout: 5)
        }
    }

    @MainActor
    func testPreventedShadowDOMSubmissionDoesNotLegitimizeAnAutomaticOne() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The shadow and light forms finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // The shadow form's prevented submit never reaches window. A capture
        // listener on its already-resolved root must retract its activation
        // before the light form's same-address automatic submission.
        holder.webView.loadHTMLString("""
            <div id="host"></div>
            <script>
            document.getElementById("host").attachShadow({mode: "open"}).innerHTML =
                `<form action="about:blank" method="get" onsubmit="event.preventDefault(); setTimeout(() => window.__prevented = true, 0)">
                 <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
                 </form>`;
            </script>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A prevented shadow submission legitimized an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let activationTime = ContinuousClock.now
        let click = NSPoint(x: 120, y: 120)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        try await waitForPreventedSubmission(in: holder, activatedAt: activationTime)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testFormWithAnActionNamedFieldSubmissionSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            let holder = WebViewHolder()
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
                styleMask: .borderless, backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = holder.webView
            defer { window.close() }
            let pageReady = expectation(description: "The named-action form page finished loading")
            holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
            // A control named "action" shadows the form's action property,
            // so attribution must not read the submission address from it.
            holder.webView.loadHTMLString("""
                <form action="about:blank" method="get">
                <input type="hidden" name="action" value="shadowed">
                <input type="hidden" name="q" value="named">
                <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
                </form>
                """, baseURL: nil)
            await fulfillment(of: [pageReady], timeout: 15)
            holder.onNavigationFinished = nil
            let submitted = expectation(description: "WebKit allowed the named-action form submission")
            holder.onUserInitiatedMainFrameNavigation = {
                view.webTabDidActivateLink(tabId)
                submitted.fulfill()
            }
            let click = NSPoint(x: 120, y: 120)
            let timestamp = ProcessInfo.processInfo.systemUptime
            let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
            ))
            let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
            ))
            holder.webView.mouseDown(with: mouseDown)
            holder.webView.mouseUp(with: mouseUp)
            await fulfillment(of: [submitted], timeout: 5)
        }
    }

    @MainActor
    func testPreventedSubmissionDoesNotLegitimizeAnAutomaticOne() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The two-form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // Form A is prevented (SPA validation); its activation must not
        // legitimize the automatic submission of form B to another address.
        holder.webView.loadHTMLString("""
            <form action="about:srcdoc" method="get" onsubmit="event.preventDefault()">
            <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A stale prevented activation legitimized an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let click = NSPoint(x: 120, y: 120)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testIframeActivationDoesNotLegitimizeAMainFrameSubmission() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The iframe page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // The iframe submission navigates only its subframe and leaves no
        // main-frame intent behind. Its automatic main-frame counterpart uses
        // the same address: neither the address match nor the leftover
        // subframe activation may legitimize it.
        holder.webView.loadHTMLString("""
            <iframe style="position:fixed;left:0;top:0;width:240px;height:80px;border:0"
             onload="window.__iframeLoads = (window.__iframeLoads || 0) + 1"
             srcdoc="&lt;form action='about:blank' method='get'>&lt;input type='submit' style='position:fixed;left:0;top:0;width:240px;height:80px'>&lt;/form>"></iframe>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="mainframe">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The scripted main-frame submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=mainframe" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("An iframe activation legitimized a main-frame submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let click = NSPoint(x: 120, y: 130)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        let activationTime = ContinuousClock.now
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        try await waitForIframeSubmission(in: holder, activatedAt: activationTime)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').requestSubmit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testIframeTopLevelFormSubmissionSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            let tabId = try XCTUnwrap(view.currentTabId)
            let holder = WebViewHolder()
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
                styleMask: .borderless, backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = holder.webView
            defer { window.close() }
            let pageReady = expectation(description: "The iframe page finished loading")
            holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
            // A form inside the iframe with target="_top" navigates the main
            // frame when the user clicks its submit button; the iframe's
            // activation names exactly the address that navigation targets.
            holder.webView.loadHTMLString("""
                <iframe style="position:fixed;left:0;top:0;width:240px;height:80px;border:0"
                 srcdoc="&lt;form action='about:blank' method='get' target='_top'>&lt;input type='hidden' name='q' value='frame'>&lt;input type='submit' style='position:fixed;left:0;top:0;width:240px;height:80px'>&lt;/form>"></iframe>
                """, baseURL: nil)
            await fulfillment(of: [pageReady], timeout: 15)
            holder.onNavigationFinished = nil
            let submitted = expectation(description: "WebKit allowed the iframe's top-level submission")
            holder.onUserInitiatedMainFrameNavigation = {
                view.webTabDidActivateLink(tabId)
                submitted.fulfill()
            }
            let click = NSPoint(x: 120, y: 120)
            let timestamp = ProcessInfo.processInfo.systemUptime
            let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
            ))
            let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
                windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
            ))
            holder.webView.mouseDown(with: mouseDown)
            holder.webView.mouseUp(with: mouseUp)
            await fulfillment(of: [submitted], timeout: 5)
        }
    }

    @MainActor
    func testReturnInAMultilineFieldDoesNotVouchForAnAutomaticSubmission() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // Return inside the textarea inserts a newline and submits nothing,
        // so it must not vouch for the automatic submission of form B to the
        // same address that follows.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get">
            <textarea autofocus style="position:fixed;left:0;top:0;width:240px;height:80px"></textarea>
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A newline keystroke vouched for an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let timestamp = ProcessInfo.processInfo.systemUptime
        let keyDown = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil,
            characters: "\r", charactersIgnoringModifiers: "\r",
            isARepeat: false, keyCode: 36
        ))
        let keyUp = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyUp, location: .zero, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil,
            characters: "\r", charactersIgnoringModifiers: "\r",
            isARepeat: false, keyCode: 36
        ))
        holder.webView.keyDown(with: keyDown)
        holder.webView.keyUp(with: keyUp)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testAPreventedSubmissionRetractsItsActivation() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The two-form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // Clicking form A's submit button records an activation, but the
        // page prevents that submission, so the activation is retracted and
        // the automatic submission of form B to the same address must not
        // consume it.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get" onsubmit="event.preventDefault(); setTimeout(() => window.__prevented = true, 0)">
            <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A retracted activation legitimized an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let click = NSPoint(x: 120, y: 120)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        // Wait until the page observed the prevented submission. The
        // retraction timer was queued ahead of the page's flag timer (the
        // capture listener runs first), and the retraction message precedes
        // this poll's response on the script message channel, so the token
        // is already gone before form B submits.
        try await waitForPreventedSubmission(in: holder)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testAClickPreventedBeforeSubmissionRetractsItsActivation() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The two-form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // Preventing the click stops submission before any submit event
        // exists. Its activation must still be retracted before form B's
        // same-address automatic submission.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get">
            <input type="submit" onclick="event.preventDefault(); setTimeout(() => window.__prevented = true, 0)" style="position:fixed;left:0;top:0;width:240px;height:80px">
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A click prevented before submission legitimized an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let click = NSPoint(x: 120, y: 120)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        try await waitForPreventedSubmission(in: holder)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testAConstraintValidationFailureRetractsItsActivation() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The two-form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // Constraint validation fires invalid, not submit. The invalid
        // listener retracts the click's activation before form B submits to
        // the same address.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get">
            <input type="text" required oninvalid="window.__prevented = true">
            <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A validation-blocked submission legitimized an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let click = NSPoint(x: 120, y: 120)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        try await waitForPreventedSubmission(in: holder)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testAKeypressPreventedBeforeSubmissionRetractsItsActivation() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The keypress page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // The keydown itself is not prevented; the legacy keypress handler
        // blocks implicit submission, so no submit event ever arrives.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get">
            <input type="text" autofocus onkeypress="event.preventDefault(); window.__prevented = true">
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        _ = try await holder.webView.evaluateJavaScript("document.querySelector('input[type=text]').focus()")
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A keypress-prevented activation legitimized an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let timestamp = ProcessInfo.processInfo.systemUptime
        let keyDown = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil,
            characters: "\r", charactersIgnoringModifiers: "\r",
            isARepeat: false, keyCode: 36
        ))
        let keyUp = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyUp, location: .zero, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil,
            characters: "\r", charactersIgnoringModifiers: "\r",
            isARepeat: false, keyCode: 36
        ))
        holder.webView.keyDown(with: keyDown)
        holder.webView.keyUp(with: keyUp)
        try await waitForPreventedSubmission(in: holder)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testReturnOnANonSubmittingControlDoesNotVouchForAnAutomaticSubmission() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // Return on a plain button submits nothing — only text-entry fields
        // submit implicitly — so it must not vouch for the automatic
        // submission of form B to the same address that follows.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get">
            <input type="button" value="plain" autofocus>
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A keystroke on a plain button vouched for an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let timestamp = ProcessInfo.processInfo.systemUptime
        let keyDown = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil,
            characters: "\r", charactersIgnoringModifiers: "\r",
            isARepeat: false, keyCode: 36
        ))
        let keyUp = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyUp, location: .zero, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil,
            characters: "\r", charactersIgnoringModifiers: "\r",
            isARepeat: false, keyCode: 36
        ))
        holder.webView.keyDown(with: keyDown)
        holder.webView.keyUp(with: keyUp)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testAPropagationStoppedPreventedSubmissionRetractsItsActivation() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The two-form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // stopPropagation keeps the prevented submit event from bubbling to
        // window, but the retraction reads defaultPrevented after dispatch
        // completes, so the activation is still withdrawn and form B's
        // automatic submission to the same address must not consume it.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get" onsubmit="event.preventDefault(); event.stopPropagation(); setTimeout(() => window.__prevented = true, 0)">
            <input type="submit" style="position:fixed;left:0;top:0;width:240px;height:80px">
            </form>
            <form id="b" action="about:blank" method="get">
            <input type="hidden" name="q" value="auto">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=auto" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A retracted activation legitimized an automatic submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        let click = NSPoint(x: 120, y: 120)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        // Wait until the page observed the prevented submission. The
        // retraction timer was queued ahead of the page's flag timer (the
        // capture listener runs first), and the retraction message precedes
        // this poll's response on the script message channel, so the token
        // is already gone before form B submits.
        try await waitForPreventedSubmission(in: holder)
        _ = try await holder.webView.evaluateJavaScript("document.getElementById('b').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testScriptedRequestSubmitKeepsAPendingRealmLoad() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 240, height: 160),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = holder.webView
        defer { window.close() }
        let pageReady = expectation(description: "The form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // GET submission replaces the action's query with the form data, so
        // a named field makes the resulting URL predictable.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get">
            <input type="text" style="position:fixed;left:0;top:0;width:240px;height:60px">
            <input type="hidden" name="q" value="scripted">
            <input type="submit">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The scripted requestSubmit navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=scripted" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("A scripted requestSubmit() was reported as a user submission")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        // Clicking an unrelated field is trusted input, but it activates no
        // submit control: the scripted requestSubmit() that follows must not
        // supersede the pending Realm load.
        let click = NSPoint(x: 120, y: 130)
        let timestamp = ProcessInfo.processInfo.systemUptime
        let mouseDown = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let mouseUp = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: click, modifierFlags: [], timestamp: timestamp,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        holder.webView.mouseDown(with: mouseDown)
        holder.webView.mouseUp(with: mouseUp)
        _ = try await holder.webView.evaluateJavaScript("document.querySelector('form').requestSubmit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testAutomaticFormSubmissionKeepsAPendingRealmLoad() async throws {
        let documents = try discoveryDocuments(membership: "invite-only")
        let profile = NavigationGate()
        defer { profile.release() }
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        let holder = WebViewHolder()
        let pageReady = expectation(description: "The form page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        // GET submission replaces the action's query with the form data, so
        // a named field makes the resulting URL predictable.
        holder.webView.loadHTMLString("""
            <form action="about:blank" method="get">
            <input type="hidden" name="q" value="submitted"><input type="submit">
            </form>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 15)
        let submitted = expectation(description: "The automatic submission navigated")
        holder.onNavigationFinished = { _, url in
            guard url?.absoluteString == "about:blank?q=submitted" else { return }
            submitted.fulfill()
        }
        holder.onUserInitiatedMainFrameNavigation = {
            XCTFail("An automatic form submission was reported as a user gesture")
            view.webTabDidActivateLink(tabId)
        }
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }

        // A timer-triggered form.submit() has no mouse or key activation.
        _ = try await holder.webView.evaluateJavaScript("document.querySelector('form').submit()")
        await fulfillment(of: [submitted], timeout: 5)
        profile.release()

        try await waitUntil { view.pendingRealmInvite(for: tabId) != nil }
        XCTAssertEqual(view.pendingInviteRedeem?.uri, realmURI)
    }

    @MainActor
    func testUserReloadSupersedesAPendingRealmLoad() async throws {
        try await assertNoEnrollment { view in
            view.reloadCurrentTab()
        }
    }

    @MainActor
    func testInviteRedemptionPersistsAfterNavigatingAway() async throws {
        let preferences = try makePreferences()
        let documents = try discoveryDocuments(membership: "invite-only")
        let inviteText = try makeInviteText()
        let join = NavigationGate()
        defer { join.release() }
        let unexpectedDiscovery = expectation(description: "A stale redemption must not reopen the Realm")
        unexpectedDiscovery.isInverted = true
        let view = BrowserViewModel(
            realmPreferences: preferences,
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if join.waiting { unexpectedDiscovery.fulfill() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            inviteMembershipExchange: { profile, code, _, _ in
                XCTAssertEqual(profile.realmName, self.realmName)
                XCTAssertEqual(code, inviteText)
                await join.wait()
                return #"{"member_id":"member","role":"viewer","key_id":"key"}"#
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { view.pendingInviteRedeem != nil }
        view.confirmInviteRedeem(try XCTUnwrap(view.pendingInviteRedeem), code: inviteText)
        try await waitUntil { join.waiting }
        view.navigateCurrentTab(to: "https://new.example/")
        join.release()

        try await waitUntil { preferences.stringArray(forKey: "actr.redeemedRealms") == [self.realmName] }
        await fulfillment(of: [unexpectedDiscovery], timeout: 0.25)
        XCTAssertEqual(view.currentTab?.url?.absoluteString, "https://new.example/")
        XCTAssertNil(view.pendingInviteRedeem)
    }

    @MainActor
    func testOpenRealmImportsInTheBackgroundAfterJoining() async throws {
        try await assertBackgroundFrontImport(membership: "open", withInvite: false)
    }

    @MainActor
    func testOpenRealmRedeemsExplicitInviteBeforeLoadingFront() async throws {
        try await assertBackgroundFrontImport(membership: "open", withInvite: true)
    }

    @MainActor
    func testEmbeddedInviteImportsInTheBackgroundAfterRedemption() async throws {
        try await assertBackgroundFrontImport(membership: "invite-only", withInvite: true)
    }

    @MainActor
    func testRestoredRealmKeepsDynamicTitleAfterFrontActivation() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let fixture = try makeFrontArchive(in: directory)
        let frontDigest = try digest(Data(contentsOf: fixture.archive))
        var documents = try discoveryDocuments(membership: "open", frontDigest: frontDigest)
        documents["https://publisher.example/.well-known/actr"] = try publisherDescriptor(
            keyId: fixture.keyId, publicKey: fixture.publicKey
        )
        let preferences = try makePreferences()
        preferences.set([realmName], forKey: "actr.redeemedRealms")
        var savedTitles: [String] = []
        var visits: [Tab] = []
        let view = BrowserViewModel(
            realmPreferences: preferences,
            realmTrustDirectory: realmTrustDirectory,
            appRepository: AppRepository(database: DatabaseManager(path: ":memory:")),
            guestStorageDatabase: GuestStorageDatabase(database: GuestLocalStorage(path: ":memory:")),
            fetchRealmDocument: { url, _ in
                try XCTUnwrap(documents[url.absoluteString])
            },
            joinOpenRealm: { _ in },
            downloadArchive: { _ in fixture.archive },
            historyVisitRecorder: { visits.append($0) },
            saveBrowserSession: { tabs, _ in savedTitles.append(contentsOf: tabs.map(\.title)) }
        )
        let restoredTabId = UUID()
        defer { RealmServiceBindings.shared.remove(restoredTabId) }
        ActrPackageCache.$rootOverrideForTesting.withValue(directory.appendingPathComponent("cache")) {
            ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(directory.appendingPathComponent("trust")) {
                view.restoreSessionIfNeeded {
                    BrowserDataRepository.RestoredSession(tabs: [
                        .init(id: restoredTabId, title: "Saved Runtime Title", address: realmURI)
                    ], activeTabIndex: 0)
                }
            }
        }

        XCTAssertEqual(view.tabs.count, 1)
        XCTAssertEqual(view.currentTab?.id, restoredTabId)
        XCTAssertEqual(view.currentTab?.title, "Saved Runtime Title")
        try await waitUntil {
            guard let tab = view.tabs.first(where: { $0.id == restoredTabId }) else { return false }
            return tab.appId != nil || tab.actrOpenFailure != nil
        }
        let realmTab = try XCTUnwrap(view.tabs.first { $0.id == restoredTabId })
        if let failure = realmTab.actrOpenFailure {
            XCTFail("Realm activation failed: \(failure.rawValue)")
            return
        }
        XCTAssertEqual(realmTab.unifiedScript, fixture.script)
        XCTAssertEqual(realmTab.title, "Saved Runtime Title")
        XCTAssertEqual(savedTitles.last, "Saved Runtime Title")
        XCTAssertTrue(visits.isEmpty)

        view.updateTabTitle(for: restoredTabId, title: "Later Runtime Title")
        XCTAssertEqual(view.currentTab?.title, "Later Runtime Title")
        XCTAssertEqual(savedTitles.last, "Later Runtime Title")
    }

    @MainActor
    private func assertBackgroundFrontImport(membership: String, withInvite: Bool) async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let fixture = try makeFrontArchive(in: directory)
        let frontDigest = try digest(Data(contentsOf: fixture.archive))
        let cacheDirectory = directory.appendingPathComponent("cache", isDirectory: true)
        let trustDirectory = directory.appendingPathComponent("trust", isDirectory: true)
        let publisherStore = trustDirectory.appendingPathComponent("verified-publishers.json")
        let apps = AppRepository(database: DatabaseManager(path: ":memory:"))
        let appId = "publisher.example/echo-front@1.0.0"
        let invite = withInvite ? try makeInviteText() : nil
        let instanceURL = try XCTUnwrap(URL(string: realmURI))
        let linkURL = try invite.map { try linkCarryingInvite($0, to: instanceURL) } ?? instanceURL
        var documents = try discoveryDocuments(membership: membership, frontDigest: frontDigest)
        documents["https://publisher.example/.well-known/actr"] = try publisherDescriptor(
            keyId: fixture.keyId, publicKey: fixture.publicKey
        )
        let profile = NavigationGate()
        let join = NavigationGate()
        defer {
            profile.release()
            join.release()
        }
        var joined = false
        var joinAttempts = 0
        var downloads = 0
        var savedSelection: UUID?
        var savedAddresses: [String] = []
        var visits: [Tab] = []
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            appRepository: apps,
            guestStorageDatabase: GuestStorageDatabase(database: GuestLocalStorage(path: ":memory:")),
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo", !profile.waiting { await profile.wait() }
                if url.host == "publisher.example" { XCTAssertTrue(joined) }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            joinOpenRealm: { admission in
                XCTAssertEqual(membership, "open")
                XCTAssertNil(invite, "An explicit invite must not use invite-free admission")
                XCTAssertEqual(admission.info.realmName, self.realmName)
                joinAttempts += 1
                await join.wait()
                joined = true
            },
            inviteMembershipExchange: { profile, code, _, _ in
                XCTAssertEqual(profile.realmName, self.realmName)
                XCTAssertEqual(code, invite)
                joinAttempts += 1
                await join.wait()
                joined = true
                return #"{"member_id":"member","role":"editor","key_id":"key"}"#
            },
            confirmRealmMembership: { _ in false },
            downloadArchive: { url in
                XCTAssertEqual(url.absoluteString, "https://publisher.example/echo-front.actr")
                XCTAssertTrue(joined)
                downloads += 1
                let downloaded = directory.appendingPathComponent("download-\(downloads).actr")
                try FileManager.default.copyItem(at: fixture.archive, to: downloaded)
                return downloaded
            },
            historyVisitRecorder: { visits.append($0) },
            saveBrowserSession: { tabs, selection in
                savedSelection = selection
                savedAddresses.append(contentsOf: tabs.compactMap { $0.url?.absoluteString })
            }
        )
        view.navigateCurrentTab(to: "https://old.example/")
        let tabId = try XCTUnwrap(view.currentTabId)
        defer { RealmServiceBindings.shared.remove(tabId) }
        let cachedArchive = ActrPackageCache.$rootOverrideForTesting.withValue(cacheDirectory) {
            ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(trustDirectory) {
                view.navigateCurrentTab(to: linkURL.absoluteString)
            }
            return ActrPackageCache.archiveURL(forDigest: frontDigest)
        }
        try await waitUntil { profile.waiting }
        XCTAssertEqual(joinAttempts, 0)
        profile.release()
        try await waitUntil { join.waiting }
        XCTAssertNil(view.pendingInviteRedeem)
        XCTAssertEqual(view.currentTab?.url?.absoluteString, "https://old.example/")
        XCTAssertNil(view.currentTab?.appId)
        XCTAssertEqual(downloads, 0)
        XCTAssertTrue(visits.isEmpty)
        if withInvite {
            XCTAssertTrue(view.inviteRedemptionInFlight)
            view.navigateCurrentTab(to: linkURL.absoluteString)
            view.openURLInNewTab(linkURL)
            XCTAssertEqual(view.tabs.map(\.id), [tabId])
        }
        let other = view.addNewTab(focusAddressBar: false).id
        view.navigateCurrentTab(to: "https://active.example/")
        join.release()

        try await waitUntil { view.tabs.first { $0.id == tabId }?.appId != nil }
        let realmTab = try XCTUnwrap(view.tabs.first { $0.id == tabId })
        XCTAssertEqual(view.currentTabId, other)
        XCTAssertEqual(view.actriumMode, .focus(tabId: other))
        XCTAssertEqual(view.currentTab?.url?.absoluteString, "https://active.example/")
        XCTAssertEqual(savedSelection, other)
        XCTAssertFalse(savedAddresses.contains { ActrLinkInvite.invite(from: $0) != nil })
        XCTAssertEqual(realmTab.url?.absoluteString, realmURI)
        XCTAssertEqual(realmTab.appId, appId)
        XCTAssertEqual(realmTab.unifiedScript, fixture.script)
        // The console instance name comes from the signed App Profile, not
        // the Front package's application name ("echo-front").
        XCTAssertEqual(realmTab.title, "Echo")
        XCTAssertEqual(visits.map(\.url), [instanceURL])
        XCTAssertEqual(visits.map(\.title), ["Echo"])
        XCTAssertEqual(realmTab.verifiedAppName, "echo-front")
        XCTAssertEqual(joinAttempts, 1)
        XCTAssertEqual(downloads, 1)
        XCTAssertTrue(FileManager.default.fileExists(atPath: cachedArchive.path))
        XCTAssertEqual(apps.getByBundleId(appId)?.sourcePath, cachedArchive.standardizedFileURL.path)
        let pinnedKeys = try JSONDecoder().decode([String: [[String: String]]].self, from: Data(contentsOf: publisherStore))
        XCTAssertEqual(pinnedKeys["publisher.example"], [[
            "public_key": fixture.publicKey.base64EncodedString(), "key_id": fixture.keyId
        ]])

        view.updateTabURL(for: tabId, url: try XCTUnwrap(URL(string: "https://old.example/late")))
        XCTAssertEqual(view.tabs.first { $0.id == tabId }?.url?.absoluteString, realmURI)
        if !withInvite {
            view.switchToTab(id: tabId)
            view.navigateCurrentTab(to: realmURI)
            try await waitUntil("second visit") { visits.count == 2 }
            XCTAssertEqual(visits.map(\.url), [instanceURL, instanceURL])
            XCTAssertEqual(downloads, 1)

            ActrPackageCache.$rootOverrideForTesting.withValue(cacheDirectory) {
                ActrPackageTrustStore.$supportDirectoryOverrideForTesting.withValue(trustDirectory) {
                    view.openURLInNewTab(instanceURL)
                }
            }
            try await waitUntil("history link visit") { visits.count == 3 }
            XCTAssertEqual(visits.map(\.url), [instanceURL, instanceURL, instanceURL])
        }
    }

    @MainActor
    func testDistinctEmbeddedInvitesSurviveOverlappingDiscovery() async throws {
        try await assertOverlappingInvites(navigateAwayFromSecondTab: false)
    }

    @MainActor
    func testQueuedInviteUsesTheNewlyAcceptedProfileBeforeOpenAdmission() async throws {
        let preferences = try makePreferences()
        let realmURL = try XCTUnwrap(URL(string: realmURI))
        let blockerURL = try XCTUnwrap(URL(string: "actr://other.example/other"))
        let invite = try makeInviteText()
        let blockerInvite = try makeInviteText(for: "other@other.example", secretByte: 2)
        let inviteLink = try linkCarryingInvite(invite, to: realmURL)
        let blockerLink = try linkCarryingInvite(blockerInvite, to: blockerURL)
        let signer = Curve25519.Signing.PrivateKey()
        let original = try discoveryDocuments(membership: "open", signer: signer)
        let updated = try profile(membership: "open", signer: signer, sequence: 2).0
        let blockerDocuments = try discoveryDocuments(membership: "invite-only", for: blockerURL)
        let blocker = NavigationGate()
        let exchange = NavigationGate()
        defer {
            blocker.release()
            exchange.release()
        }
        let earlyOpenJoin = expectation(description: "The queued invite must retain priority through redemption")
        earlyOpenJoin.isInverted = true
        var profileFetches = 0
        var inviteSettled = false
        var joinOrder: [String] = []
        let view = BrowserViewModel(
            realmPreferences: preferences,
            realmTrustDirectory: realmTrustDirectory,
            pendingRealmInvites: PendingRealmInvites(),
            fetchRealmDocument: { url, _ in
                if url.host == "publisher.example" { throw CancellationError() }
                if url.path == "/apps/echo" {
                    profileFetches += 1
                    if profileFetches > 1 { return updated }
                }
                return try XCTUnwrap(original[url.absoluteString] ?? blockerDocuments[url.absoluteString])
            },
            joinOpenRealm: { admission in
                XCTAssertEqual(admission.info.realmName, self.realmName)
                XCTAssertEqual(admission.info.sequence, 2)
                if !inviteSettled { earlyOpenJoin.fulfill() }
                joinOrder.append("open")
            },
            inviteMembershipExchange: { profile, code, _, _ in
                if code == blockerInvite {
                    joinOrder.append("blocker")
                    await blocker.wait()
                    return #"{"member_id":"blocker","role":"viewer","key_id":"key"}"#
                }
                XCTAssertEqual(code, invite)
                XCTAssertEqual(profile.realmName, self.realmName)
                XCTAssertEqual(profile.sequence, 2)
                joinOrder.append("invite")
                await exchange.wait()
                inviteSettled = true
                return #"{"member_id":"editor","role":"editor","key_id":"key"}"#
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        func acceptedSequence() -> UInt64? {
            try? AppProfileStore.currentRealm(realmName, preferences: preferences)?.accepted.info.sequence
        }

        view.navigateCurrentTab(to: blockerLink.absoluteString)
        try await waitUntil { blocker.waiting }
        view.openURLInNewTab(inviteLink)
        let invitedTab = try XCTUnwrap(view.currentTabId)
        try await waitUntil { acceptedSequence() == 1 }
        view.openURLInNewTab(realmURL)
        let plainTab = try XCTUnwrap(view.currentTabId)
        try await waitUntil { acceptedSequence() == 2 }
        XCTAssertEqual(joinOrder, ["blocker"])

        blocker.release()
        try await waitUntil { exchange.waiting }
        await fulfillment(of: [earlyOpenJoin], timeout: 0.25)
        XCTAssertEqual(joinOrder, ["blocker", "invite"])

        exchange.release()
        try await waitUntil {
            view.currentTab?.url == realmURL && view.tabs.first(where: { $0.id == invitedTab })?.url == realmURL
        }
        XCTAssertEqual(joinOrder, ["blocker", "invite", "open"])
        XCTAssertEqual(view.currentTabId, plainTab)
    }

    @MainActor
    func testQueuedInviteDoesNotEnrollAfterNavigatingAway() async throws {
        try await assertOverlappingInvites(navigateAwayFromSecondTab: true)
    }

    @MainActor
    func testPlainOpenWaitsForInviteExchangeToTheSameRealm() async throws {
        try await assertPlainOpenWaitsForInvite(inAnotherWindow: false)
    }

    @MainActor
    func testPlainOpenReverifiesWhenAnotherTabAdvancesTheProfileWhileItWaits() async throws {
        let preferences = try makePreferences()
        let realmURL = try XCTUnwrap(URL(string: realmURI))
        let blockerURL = try XCTUnwrap(URL(string: "actr://other.example/other"))
        let invite = try makeInviteText()
        let blockerInvite = try makeInviteText(for: "other@other.example", secretByte: 2)
        let inviteLink = try linkCarryingInvite(invite, to: realmURL)
        let blockerLink = try linkCarryingInvite(blockerInvite, to: blockerURL)
        let signer = Curve25519.Signing.PrivateKey()
        let original = try discoveryDocuments(membership: "open", signer: signer)
        let updated = try profile(membership: "open", signer: signer, sequence: 2).0
        let blockerDocuments = try discoveryDocuments(membership: "invite-only", for: blockerURL)
        let blocker = NavigationGate()
        let exchange = NavigationGate()
        defer {
            blocker.release()
            exchange.release()
        }
        var profileFetches = 0
        var plainJoinSequences: [UInt64] = []
        let view = BrowserViewModel(
            realmPreferences: preferences,
            realmTrustDirectory: realmTrustDirectory,
            pendingRealmInvites: PendingRealmInvites(),
            fetchRealmDocument: { url, _ in
                if url.host == "publisher.example" { throw CancellationError() }
                if url.path == "/apps/echo" {
                    profileFetches += 1
                    // Fetches 1-2 are the invited tab's and the first plain
                    // tab's discovery (sequence 1). The second plain tab
                    // discovers the republished profile (sequence 2).
                    if profileFetches > 2 { return updated }
                }
                return try XCTUnwrap(original[url.absoluteString] ?? blockerDocuments[url.absoluteString])
            },
            joinOpenRealm: { admission in
                XCTAssertEqual(admission.info.realmName, self.realmName)
                plainJoinSequences.append(admission.info.sequence)
            },
            inviteMembershipExchange: { profile, code, _, _ in
                if code == blockerInvite {
                    await blocker.wait()
                    return #"{"member_id":"blocker","role":"viewer","key_id":"key"}"#
                }
                XCTAssertEqual(code, invite)
                await exchange.wait()
                return #"{"member_id":"editor","role":"editor","key_id":"key"}"#
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        func acceptedSequence() -> UInt64? {
            try? AppProfileStore.currentRealm(realmName, preferences: preferences)?.accepted.info.sequence
        }

        view.navigateCurrentTab(to: blockerLink.absoluteString)
        try await waitUntil("blocker exchange started") { blocker.waiting }
        view.openURLInNewTab(inviteLink)
        let invitedTab = try XCTUnwrap(view.currentTabId)
        try await waitUntil("invited discovery accepted sequence 1") { acceptedSequence() == 1 }
        view.openURLInNewTab(realmURL)
        let firstPlainTab = try XCTUnwrap(view.currentTabId)
        // The first plain link verified sequence 1 and is waiting for the invite.
        try await waitUntil("first plain discovery fetched the profile") { profileFetches == 2 }

        // While the invite is still pending, another tab discovers and accepts
        // the republished Profile (sequence 2).
        view.openURLInNewTab(realmURL)
        let secondPlainTab = try XCTUnwrap(view.currentTabId)
        try await waitUntil("another tab advanced the accepted profile") { acceptedSequence() == 2 }

        blocker.release()
        try await waitUntil("invited exchange started") { exchange.waiting }
        exchange.release()

        // The first plain link must not silently drop the navigation: it
        // should re-verify the latest Profile and join under it, just like
        // the second plain link that discovered sequence 2 itself.
        try await waitUntil("both plain links joined after re-verifying") { plainJoinSequences.count == 2 }
        XCTAssertEqual(plainJoinSequences, [2, 2])
        try await waitUntil("invited tab opened the Realm") {
            view.tabs.first(where: { $0.id == invitedTab })?.url == realmURL
        }
        try await waitUntil("first plain tab opened the Realm") {
            view.tabs.first(where: { $0.id == firstPlainTab })?.url == realmURL
        }
        try await waitUntil("second plain tab opened the Realm") {
            view.tabs.first(where: { $0.id == secondPlainTab })?.url == realmURL
        }
    }

    @MainActor
    func testPlainOpenInAnotherWindowWaitsForPendingInvite() async throws {
        try await assertPlainOpenWaitsForInvite(inAnotherWindow: true)
    }

    @MainActor
    func testReloadingRealmReleasesSupersededInviteReservation() async throws {
        let address = try XCTUnwrap(URL(string: realmURI))
        let inviteLink = try linkCarryingInvite(makeInviteText(), to: address)
        let documents = try discoveryDocuments(membership: "open")
        let profileGate = NavigationGate()
        defer { profileGate.release() }
        var profileFetches = 0
        var openAttempts = 0
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            pendingRealmInvites: PendingRealmInvites(),
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" {
                    profileFetches += 1
                    if profileFetches == 1 { await profileGate.wait() }
                }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            joinOpenRealm: { _ in
                openAttempts += 1
                throw CancellationError()
            },
            inviteMembershipExchange: { _, _, _, _ in
                XCTFail("The superseded invite reached the Issuer")
                throw CancellationError()
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        view.tabs[0].url = address
        view.tabs[0].systemTabType = nil
        view.navigateCurrentTab(to: inviteLink.absoluteString)
        try await waitUntil { profileGate.waiting }

        view.reloadCurrentTab()

        try await waitUntil { openAttempts == 1 }
        XCTAssertEqual(profileFetches, 2)
    }

    @MainActor
    private func assertPlainOpenWaitsForInvite(inAnotherWindow: Bool) async throws {
        let instanceURL = try XCTUnwrap(URL(string: realmURI))
        let invite = try makeInviteText()
        let inviteURL = try linkCarryingInvite(invite, to: instanceURL)
        let documents = try discoveryDocuments(membership: "open")
        let pendingInvites = PendingRealmInvites()
        let preferences = try makePreferences()
        let inviteProfile = NavigationGate()
        let inviteExchange = NavigationGate()
        defer {
            inviteProfile.release()
            inviteExchange.release()
        }
        var profileRequests = 0
        var joinOrder: [String] = []
        var inviteSettled = false
        let earlyOpenJoin = expectation(description: "Invite-free admission must wait for the invite")
        earlyOpenJoin.isInverted = true
        let fetch: @MainActor (URL, String) async throws -> Data = { url, _ in
            if url.host == "publisher.example" { throw CancellationError() }
            if url.path == "/apps/echo" {
                profileRequests += 1
                if profileRequests == 1 { await inviteProfile.wait() }
            }
            return try XCTUnwrap(documents[url.absoluteString])
        }
        let joinOpen: @MainActor (RealmJoinService.VerifiedProfile) async throws -> Void = { profile in
            XCTAssertEqual(profile.info.realmName, self.realmName)
            if !inviteSettled { earlyOpenJoin.fulfill() }
            joinOrder.append("open")
        }
        let invitedWindow = BrowserViewModel(
            realmPreferences: preferences,
            realmTrustDirectory: realmTrustDirectory,
            pendingRealmInvites: pendingInvites,
            fetchRealmDocument: fetch,
            joinOpenRealm: joinOpen,
            inviteMembershipExchange: { profile, code, _, _ in
                XCTAssertEqual(profile.realmName, self.realmName)
                XCTAssertEqual(code, invite)
                joinOrder.append("invite")
                await inviteExchange.wait()
                inviteSettled = true
                return #"{"member_id":"editor","role":"editor","key_id":"key"}"#
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )
        let plainWindow = inAnotherWindow ? BrowserViewModel(
            realmPreferences: preferences,
            realmTrustDirectory: realmTrustDirectory,
            pendingRealmInvites: pendingInvites,
            fetchRealmDocument: fetch,
            joinOpenRealm: joinOpen,
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        ) : invitedWindow

        invitedWindow.navigateCurrentTab(to: inviteURL.absoluteString)
        try await waitUntil { inviteProfile.waiting }
        if !inAnotherWindow {
            inviteProfile.release()
            try await waitUntil { inviteExchange.waiting }
        }
        plainWindow.openURLInNewTab(instanceURL)
        try await waitUntil { profileRequests == 2 }
        if inAnotherWindow {
            XCTAssertTrue(joinOrder.isEmpty)
            inviteProfile.release()
            try await waitUntil { inviteExchange.waiting }
            // Closing the invited window must preserve the reservation until
            // its already-started exchange completes.
            invitedWindow.invalidateRealmNavigationForWindowClose()
        }
        await fulfillment(of: [earlyOpenJoin], timeout: 0.25)
        XCTAssertEqual(joinOrder, ["invite"])

        inviteExchange.release()
        try await waitUntil { plainWindow.currentTab?.url == instanceURL }
        XCTAssertEqual(joinOrder, ["invite", "open"])
        XCTAssertNil(plainWindow.pendingInviteRedeem)
    }

    @MainActor
    private func assertOverlappingInvites(navigateAwayFromSecondTab: Bool) async throws {
        let firstURL = try XCTUnwrap(URL(string: realmURI))
        let secondURL = try XCTUnwrap(URL(string: "actr://other.example/other"))
        let secondRealm = "other@other.example"
        let firstInvite = try makeInviteText()
        let secondInvite = try makeInviteText(for: secondRealm, secretByte: 2)
        let firstLink = try linkCarryingInvite(firstInvite, to: firstURL)
        let secondLink = try linkCarryingInvite(secondInvite, to: secondURL)
        let firstDocuments = try discoveryDocuments(membership: "invite-only", for: firstURL)
        let secondDocuments = try discoveryDocuments(membership: "invite-only", for: secondURL)
        let firstProfile = NavigationGate()
        let secondProfile = NavigationGate()
        let firstJoin = NavigationGate()
        defer {
            firstProfile.release()
            secondProfile.release()
            firstJoin.release()
        }

        let earlySecondJoin = expectation(description: "The second exchange must wait for the first")
        earlySecondJoin.isInverted = true
        var firstJoinFinished = false
        var secondProfileReturned = false
        var joinAttempts: [String] = []
        let preferences = try makePreferences()
        let view = BrowserViewModel(
            realmPreferences: preferences,
            realmTrustDirectory: realmTrustDirectory,
            pendingRealmInvites: PendingRealmInvites(),
            fetchRealmDocument: { url, _ in
                if url.host == "publisher.example" { throw CancellationError() }
                if url.path == "/apps/echo" { await firstProfile.wait() }
                if url.path == "/apps/other" {
                    await secondProfile.wait()
                    secondProfileReturned = true
                }
                return try XCTUnwrap(firstDocuments[url.absoluteString] ?? secondDocuments[url.absoluteString])
            },
            inviteMembershipExchange: { profile, code, _, _ in
                joinAttempts.append(code)
                if code == firstInvite {
                    XCTAssertEqual(profile.realmName, self.realmName)
                    await firstJoin.wait()
                    firstJoinFinished = true
                    return #"{"member_id":"first","role":"editor","key_id":"key"}"#
                }
                XCTAssertEqual(code, secondInvite)
                XCTAssertEqual(profile.realmName, secondRealm)
                if !firstJoinFinished { earlySecondJoin.fulfill() }
                return #"{"member_id":"second","role":"editor","key_id":"key"}"#
            },
            confirmRealmMembership: { _ in false },
            saveBrowserSession: { _, _ in }
        )

        let firstTab = try XCTUnwrap(view.currentTabId)
        view.navigateCurrentTab(to: firstLink.absoluteString)
        try await waitUntil { firstProfile.waiting }
        view.openURLInNewTab(firstLink)
        XCTAssertEqual(view.tabs.map(\.id), [firstTab])
        view.openURLInNewTab(secondLink)
        let secondTab = try XCTUnwrap(view.currentTabId)
        XCTAssertNotEqual(firstTab, secondTab)
        try await waitUntil { secondProfile.waiting }

        firstProfile.release()
        try await waitUntil { firstJoin.waiting }
        secondProfile.release()
        try await waitUntil { secondProfileReturned }
        await fulfillment(of: [earlySecondJoin], timeout: 0.25)
        XCTAssertEqual(joinAttempts, [firstInvite])
        view.openURLInNewTab(secondLink)
        XCTAssertEqual(view.tabs.map(\.id), [firstTab, secondTab])
        if navigateAwayFromSecondTab { view.navigateCurrentTab(to: "https://active.example/") }

        firstJoin.release()
        try await waitUntil { !view.inviteRedemptionInFlight }
        if navigateAwayFromSecondTab {
            XCTAssertEqual(joinAttempts, [firstInvite])
            XCTAssertEqual(preferences.stringArray(forKey: "actr.redeemedRealms"), [realmName])
            XCTAssertEqual(view.currentTab?.url?.absoluteString, "https://active.example/")
        } else {
            try await waitUntil { view.currentTab?.url == secondURL }
            XCTAssertEqual(joinAttempts, [firstInvite, secondInvite])
            XCTAssertEqual(Set(preferences.stringArray(forKey: "actr.redeemedRealms") ?? []), [realmName, secondRealm])
        }
        try await waitUntil { view.tabs.first { $0.id == firstTab }?.url == firstURL }
        XCTAssertEqual(view.currentTabId, secondTab)
        XCTAssertNil(view.pendingInviteRedeem)
    }

    @MainActor
    private func loadWebLink(in holder: WebViewHolder) async {
        let pageReady = expectation(description: "The previous page finished loading")
        holder.onNavigationFinished = { _, _ in pageReady.fulfill() }
        holder.webView.loadHTMLString("""
            <style>body { margin: 0; } a { display: block; width: 160px; height: 80px; }</style>
            <a href="about:blank?next">Next</a>
            """, baseURL: nil)
        await fulfillment(of: [pageReady], timeout: 5)
        holder.onNavigationFinished = nil
    }

    @MainActor
    private func assertNoEnrollment(after supersede: @MainActor (BrowserViewModel) async throws -> Void) async throws {
        let documents = try discoveryDocuments(membership: "open")
        let profile = NavigationGate()
        var visits: [Tab] = []
        let unwantedWork = expectation(description: "A superseded load must not enroll or download a Front")
        unwantedWork.isInverted = true
        let view = BrowserViewModel(
            realmPreferences: try makePreferences(),
            realmTrustDirectory: realmTrustDirectory,
            fetchRealmDocument: { url, _ in
                if url.path == "/apps/echo" { await profile.wait() }
                return try XCTUnwrap(documents[url.absoluteString])
            },
            joinOpenRealm: { _ in
                unwantedWork.fulfill()
                throw CancellationError()
            },
            confirmRealmMembership: { _ in false },
            downloadArchive: { _ in
                unwantedWork.fulfill()
                throw CancellationError()
            },
            historyVisitRecorder: { visits.append($0) },
            saveBrowserSession: { _, _ in }
        )
        defer { profile.release() }
        view.navigateCurrentTab(to: "https://old.example/")
        view.navigateCurrentTab(to: realmURI)
        try await waitUntil { profile.waiting }
        try await supersede(view)
        profile.release()
        await fulfillment(of: [unwantedWork], timeout: 0.25)
        XCTAssertNil(view.currentTab?.appId)
        XCTAssertNil(view.pendingInviteRedeem)
        XCTAssertTrue(visits.isEmpty)
    }

    @MainActor
    private func waitUntil(_ label: String = "Realm navigation", _ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(3)
        while !condition() && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        _ = try XCTUnwrap(condition() ? true : nil, "Timed out waiting for \(label)")
    }

    @MainActor
    private func waitForPreventedSubmission(
        in holder: WebViewHolder,
        activatedAt: ContinuousClock.Instant? = nil
    ) async throws {
        let deadline = activatedAt.map { $0 + .seconds(1) } ?? (ContinuousClock.now + .seconds(3))
        var prevented = false
        while !prevented && ContinuousClock.now < deadline {
            prevented = (try? await holder.webView.evaluateJavaScript("window.__prevented === true")) as? Bool ?? false
            if !prevented { try await Task.sleep(for: .milliseconds(10)) }
        }
        _ = try XCTUnwrap(prevented ? true : nil, "Timed out waiting for the prevented submission")
    }

    @MainActor
    private func waitForIframeSubmission(in holder: WebViewHolder, activatedAt: ContinuousClock.Instant) async throws {
        // Keep the follow-up submission within the one-second activation
        // lifetime so the original reproduction cannot pass via expiry.
        let deadline = activatedAt + .seconds(1)
        var submitted = false
        while !submitted && ContinuousClock.now < deadline {
            submitted = (try? await holder.webView.evaluateJavaScript("window.__iframeLoads >= 2")) as? Bool ?? false
            if !submitted { try await Task.sleep(for: .milliseconds(10)) }
        }
        _ = try XCTUnwrap(submitted ? true : nil, "Timed out waiting for the iframe submission")
    }

    private func makePreferences() throws -> UserDefaults {
        let suite = "ActriumTests.RealmNavigation.\(UUID())"
        let preferences = try XCTUnwrap(UserDefaults(suiteName: suite))
        addTeardownBlock { UserDefaults(suiteName: suite)?.removePersistentDomain(forName: suite) }
        return preferences
    }

    private func discoveryDocuments(
        membership: String, frontDigest: String? = nil, for realmURL: URL? = nil,
        signer: Curve25519.Signing.PrivateKey = Curve25519.Signing.PrivateKey()
    ) throws -> [String: Data] {
        let address = try realmURL ?? XCTUnwrap(URL(string: realmURI))
        let domain = try XCTUnwrap(address.host)
        let realmId = address.lastPathComponent
        let (body, keys) = try profile(
            membership: membership, frontDigest: frontDigest, realmName: "\(realmId)@\(domain)", signer: signer
        )
        let descriptor = try JSONSerialization.data(withJSONObject: [
            "version": 1,
            "authority": "actr://\(domain)",
            "services": [[
                "rel": "apps", "href": "https://\(domain)/apps", "protocol": "actr-app-profile/1"
            ]],
            "app_signing_keys": try JSONSerialization.jsonObject(with: Data(keys.utf8))
        ])
        return [
            "https://\(domain)/.well-known/actr": descriptor,
            "https://\(domain)/apps/\(realmId)": body
        ]
    }

    private func publisherDescriptor(keyId: String, publicKey: Data) throws -> Data {
        let root = Curve25519.Signing.PrivateKey()
        let now = Date()
        let formatter = ISO8601DateFormatter()
        let signed = try sign([
            "schema": "actr.publisher/v1",
            "domain": "publisher.example",
            "sequence": 1,
            "profile_signing_keys": [[
                "id": "realm-key", "algorithm": "Ed25519", "status": "active",
                "public_key": root.publicKey.rawRepresentation.base64EncodedString()
            ]],
            "keys": [[
                "id": keyId, "algorithm": "Ed25519", "status": "active",
                "public_key": publicKey.base64EncodedString()
            ]],
            "profile_issued_at": formatter.string(from: now.addingTimeInterval(-60)),
            "profile_expires_at": formatter.string(from: now.addingTimeInterval(3600))
        ], with: root)
        return try JSONSerialization.data(withJSONObject: [
            "version": 1, "authority": "actr://publisher.example",
            "services": [["rel": "contracts", "href": "https://publisher.example/contracts"]],
            "publisher": try JSONSerialization.jsonObject(with: signed)
        ])
    }

    private func profile(
        membership: String, frontDigest: String? = nil, realmName: String? = nil,
        signer: Curve25519.Signing.PrivateKey, sequence: Int = 1
    ) throws -> (Data, String) {
        let publicKey = signer.publicKey.rawRepresentation.base64EncodedString()
        let keys = try sign([
            "sequence": 1,
            "keys": [["id": "realm-key", "algorithm": "Ed25519", "public_key": publicKey, "status": "active"]]
        ], with: signer)
        var front = archive("echo-front", digest: "b")
        if let frontDigest { front["sha256"] = frontDigest }
        let body = try sign([
            "schema": "actr.app/v1",
            "sequence": sequence,
            "app": [
                "name": realmName ?? self.realmName,
                "display_name": "Echo",
                "status": "active",
                "application_template_id": "echo"
            ],
            "primary_package": "service",
            "front_package": "front",
            "packages": [
                "service": archive("echo", digest: "a"),
                "front": front
            ],
            "issuer": [
                "url": "https://issuer.example",
                "keys": [["id": "7", "algorithm": "Ed25519", "public_key": publicKey, "status": "active"]]
            ],
            "provider": [
                "id": "provider.example",
                "signaling": [[
                    "url": "wss://signal.provider.example/ws",
                    "priority": 10,
                    "control_plane_id": "provider.example/v1",
                    "ticket_audience": "signal"
                ]],
                "ice": [["urls": ["stun:stun.provider.example:3478"]]]
            ],
            "policy": ["membership": membership],
            "issued_at": "2026-07-29T00:00:00Z"
        ], with: signer)
        return (body, String(decoding: keys, as: UTF8.self))
    }

    private func archive(_ name: String, digest: String) -> [String: String] {
        [
            "href": "https://publisher.example/\(name).actr",
            "type": "publisher.example/\(name)@1.0.0",
            "sha256": String(repeating: digest, count: 64)
        ]
    }

    private func sign(_ payload: [String: Any], with key: Curve25519.Signing.PrivateKey) throws -> Data {
        let body = try JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys, .withoutEscapingSlashes])
        let signature = try key.signature(for: body)
        var document = payload
        document["signature"] = [
            "key_id": "realm-key", "algorithm": "Ed25519", "value": signature.base64EncodedString()
        ]
        return try JSONSerialization.data(withJSONObject: document)
    }

    private func makeFrontArchive(in directory: URL) throws -> (
        archive: URL, script: String, keyId: String, publicKey: Data
    ) {
        let fm = FileManager.default
        let key = Curve25519.Signing.PrivateKey()
        let publicKey = key.publicKey.rawRepresentation
        let keyId = "actr-pub-" + digest(publicKey).prefix(16)
        let script = "globalThis.realmNavigationFixture = true;"
        let files = [
            ("workload/guest.js", "workload", "text/javascript", Data(script.utf8)),
            ("ui/capability-manifest.json", "profile", "application/json", Data(#"{"hostModules":{}}"#.utf8)),
            ("proto/echo.proto", "contract", "text/plain", Data(#"syntax = "proto3"; package echo; service Echo {}"#.utf8))
        ]
        var manifest = """
        format = "actr-package/2"
        [actr]
        publisher = "publisher.example"
        name = "echo-front"
        version = "1.0.0"
        [workload]
        profile = "keel.guest/1"
        entry = "workload/guest.js"
        [workload.keel]
        runtime = "js"
        guest-api = "keel.guest/1"
        capabilities = "ui/capability-manifest.json"
        [host]
        profile = "actr.host/1"
        api = "^1"
        required-capabilities = ["ui.render"]
        [dependencies.service]
        actr = "publisher.example/echo"
        version = "=1.0.0"
        contract = "proto/echo.proto"
        required = true
        [signature]
        algorithm = "ed25519"
        key-id = "\(keyId)"
        """
        for (path, role, mediaType, bytes) in files {
            let url = directory.appendingPathComponent(path)
            try fm.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try bytes.write(to: url)
            manifest += "\n" + """
            [[files]]
            path = "\(path)"
            role = "\(role)"
            media-type = "\(mediaType)"
            size = \(bytes.count)
            sha256 = "\(digest(bytes))"
            """
        }
        let body = Data(manifest.utf8)
        try body.write(to: directory.appendingPathComponent("manifest.toml"))
        try key.signature(for: body).write(to: directory.appendingPathComponent("manifest.sig"))
        let archive = directory.appendingPathComponent("front.actr")
        let zip = Process()
        zip.executableURL = URL(fileURLWithPath: "/usr/bin/zip")
        zip.currentDirectoryURL = directory
        zip.arguments = ["-q", "-X", "-0", archive.lastPathComponent, "manifest.toml", "manifest.sig"] + files.map { $0.0 }
        try zip.run()
        zip.waitUntilExit()
        guard zip.terminationStatus == 0 else { throw URLError(.cannotCreateFile) }
        return (archive, script, keyId, publicKey)
    }

    private func digest(_ bytes: Data) -> String {
        SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
    }

    private func base64URL(_ bytes: Data) -> String {
        bytes.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    private func makeInviteText(for realm: String? = nil, secretByte: UInt8 = 1) throws -> String {
        let body = try JSONSerialization.data(withJSONObject: [
            "schema": "actr.realm-invite/v1",
            "realm": realm ?? realmName,
            "secret": base64URL(Data(repeating: secretByte, count: 32))
        ])
        return "ri_" + base64URL(body)
    }

    private func linkCarryingInvite(_ invite: String, to instanceURL: URL) throws -> URL {
        var link = try XCTUnwrap(URLComponents(url: instanceURL, resolvingAgainstBaseURL: false))
        link.queryItems = [URLQueryItem(name: "args", value: #"{"invite":"\#(invite)"}"#)]
        return try XCTUnwrap(link.url)
    }
}

private struct GatedInstanceStore: ActrServiceInstanceProviding {
    let store: MockActrServiceInstanceStore
    let beforeRecovery: @MainActor @Sendable () async -> Void

    func serviceCreate(
        packagePath: String, packageDigest: String, displayName: String?, idempotencyKey: String
    ) async throws -> ActrServiceHandle {
        try await store.serviceCreate(
            packagePath: packagePath, packageDigest: packageDigest,
            displayName: displayName, idempotencyKey: idempotencyKey
        )
    }

    func serviceRecover(actrId: String, expectedPackageDigest: String) async throws -> ActrServiceHandle {
        await beforeRecovery()
        return try await store.serviceRecover(actrId: actrId, expectedPackageDigest: expectedPackageDigest)
    }

    func resolveActrId(byAddressLabel label: String) -> String? {
        store.resolveActrId(byAddressLabel: label)
    }

    func knownDigest(actrId: String) -> String? {
        store.knownDigest(actrId: actrId)
    }
}

@MainActor
private final class NavigationGate {
    private let stream: AsyncStream<Void>
    private let signal: AsyncStream<Void>.Continuation
    private(set) var waiting = false

    init() {
        (stream, signal) = AsyncStream<Void>.makeStream()
    }

    func wait() async {
        waiting = true
        for await _ in stream { break }
    }

    func release() {
        signal.yield(())
        signal.finish()
    }
}
