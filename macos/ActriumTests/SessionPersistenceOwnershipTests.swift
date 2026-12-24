import AppKit
import XCTest
@testable import Actrium

/// Multi-window coverage for the restart snapshot (15-B B7): exactly one
/// window owns the shared session at a time. Fresh windows (⌘N, group
/// transfer destinations) must not overwrite the owner's snapshot, closing
/// the owner hands ownership to a surviving window through the window-close
/// lifecycle, and a Dock reopen after all windows closed takes ownership
/// again so browsing persists.
@MainActor
final class SessionPersistenceOwnershipTests: XCTestCase {

    /// Records every snapshot written to the shared session store.
    private final class SessionRecorder {
        private(set) var snapshots: [[String]] = []
        func save(_ tabs: [Tab], _ currentTabId: UUID?) {
            snapshots.append(tabs.compactMap { $0.url?.absoluteString })
        }
    }

    private func makeWindow(recorder: SessionRecorder) -> MainWindowController {
        MainWindowController(
            viewModel: BrowserViewModel(saveBrowserSession: recorder.save),
            historyVM: HistoryViewModel(),
            bookmarkVM: BookmarkViewModel()
        )
    }

    private func close(_ controller: MainWindowController) {
        controller.windowWillClose(
            Notification(name: NSWindow.willCloseNotification, object: controller.window)
        )
    }

    func testFreshWindowCannotEraseOwnerSession() throws {
        let recorder = SessionRecorder()
        let appDelegate = AppDelegate()
        let pageAddress = "https://page.example/"

        // Window A is the launch-restore window (session owner).
        let windowA = makeWindow(recorder: recorder)
        appDelegate.registerWindowController(windowA)
        windowA.viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(
                tabs: [.init(id: UUID(), title: "Page", address: pageAddress)],
                activeTabIndex: 0
            )
        }
        XCTAssertEqual(recorder.snapshots.last ?? [], [pageAddress])

        // Window B (⌘N): AppDelegate marks it a non-owner.
        let windowB = makeWindow(recorder: recorder)
        defer { windowB.viewModel.invalidateRealmNavigationForWindowClose() }
        appDelegate.assignSessionOwnership(to: windowB.viewModel, isLaunchRestoreWindow: false)
        XCTAssertFalse(windowB.viewModel.ownsSessionPersistence)
        appDelegate.registerWindowController(windowB)

        // Review sequence: ⌘Y History in B must not touch the snapshot.
        _ = windowB.viewModel.openSystemTab(.history)
        XCTAssertEqual(
            recorder.snapshots.last ?? [], [pageAddress],
            "Non-owner window overwrote the shared restart session"
        )

        // Closing the owner hands persistence to the surviving window via
        // the window-close callback, which persists that window's tabs.
        close(windowA)
        XCTAssertTrue(windowB.viewModel.ownsSessionPersistence)
        XCTAssertEqual(
            recorder.snapshots.last ?? [],
            windowB.viewModel.tabs.compactMap { $0.url?.absoluteString }
        )
    }

    func testGroupTransferDestinationDoesNotOverwriteOwnerSnapshot() throws {
        let recorder = SessionRecorder()
        let appDelegate = AppDelegate()
        let pageAddress = "https://page.example/"

        // Owner A with a web page.
        let windowA = makeWindow(recorder: recorder)
        defer { windowA.viewModel.invalidateRealmNavigationForWindowClose() }
        appDelegate.registerWindowController(windowA)
        windowA.viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(
                tabs: [.init(id: UUID(), title: "Page", address: pageAddress)],
                activeTabIndex: 0
            )
        }
        XCTAssertEqual(recorder.snapshots.last ?? [], [pageAddress])

        // Secondary window B (non-owner) holds a group with a web page.
        let windowB = makeWindow(recorder: recorder)
        defer { windowB.viewModel.invalidateRealmNavigationForWindowClose() }
        appDelegate.assignSessionOwnership(to: windowB.viewModel, isLaunchRestoreWindow: false)
        appDelegate.registerWindowController(windowB)
        let groupTab = Tab(title: "Group Page", url: URL(string: "https://group.example/"))
        windowB.viewModel.tabs.append(groupTab)
        windowB.viewModel.createGroupFromTabs([groupTab.id], name: "Apps", color: .blue)
        let group = try XCTUnwrap(windowB.viewModel.tabGroups.first)

        // Move Group to New Window: createWindow assigns ownership BEFORE
        // the transfer inserts tabs into the destination.
        let windowC = makeWindow(recorder: recorder)
        defer { windowC.viewModel.invalidateRealmNavigationForWindowClose() }
        appDelegate.assignSessionOwnership(to: windowC.viewModel, isLaunchRestoreWindow: false)
        let transfer = TabGroupWindowTransfer(source: windowB.viewModel, group: group)
        XCTAssertTrue(transfer.move(to: windowC.viewModel))
        appDelegate.registerWindowController(windowC)

        XCTAssertEqual(
            recorder.snapshots.last ?? [], [pageAddress],
            "Group transfer destination overwrote the owner's snapshot"
        )
    }

    func testClosedWindowCannotSaveAfterHandoff() throws {
        let recorder = SessionRecorder()
        let appDelegate = AppDelegate()
        let pageAddress = "https://page.example/"

        // Owner A with a web page; non-owner B survives.
        let windowA = makeWindow(recorder: recorder)
        appDelegate.registerWindowController(windowA)
        windowA.viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(
                tabs: [.init(id: UUID(), title: "Page", address: pageAddress)],
                activeTabIndex: 0
            )
        }
        let windowB = makeWindow(recorder: recorder)
        defer { windowB.viewModel.invalidateRealmNavigationForWindowClose() }
        appDelegate.assignSessionOwnership(to: windowB.viewModel, isLaunchRestoreWindow: false)
        appDelegate.registerWindowController(windowB)

        close(windowA)
        XCTAssertFalse(
            windowA.viewModel.ownsSessionPersistence,
            "Closing must revoke the closed window's write access"
        )
        XCTAssertTrue(windowB.viewModel.ownsSessionPersistence)
        let handedOffSnapshot = recorder.snapshots.last ?? []

        // A task retained by the closed window (e.g. restoreInstanceTab
        // awaiting serviceRecover) saves after the handoff: the snapshot
        // must stay with the surviving window.
        _ = windowA.viewModel.openSystemTab(.history)
        XCTAssertEqual(
            recorder.snapshots.last ?? [], handedOffSnapshot,
            "Closed window overwrote the surviving window's snapshot"
        )
    }

    func testDockReopenAfterAllWindowsClosedOwnsPersistence() throws {
        let recorder = SessionRecorder()
        let appDelegate = AppDelegate()
        let pageAddress = "https://page.example/"

        let windowA = makeWindow(recorder: recorder)
        appDelegate.registerWindowController(windowA)
        windowA.viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(
                tabs: [.init(id: UUID(), title: "Page", address: pageAddress)],
                activeTabIndex: 0
            )
        }
        XCTAssertEqual(recorder.snapshots.last ?? [], [pageAddress])

        // The last window closes: no heir adopts, the snapshot stays as-is.
        close(windowA)
        XCTAssertEqual(recorder.snapshots.last ?? [], [pageAddress])

        // Dock reopen: with no live owner the new window keeps ownership,
        // so its browsing persists again.
        let reopened = BrowserViewModel(saveBrowserSession: recorder.save)
        defer { reopened.invalidateRealmNavigationForWindowClose() }
        appDelegate.assignSessionOwnership(to: reopened, isLaunchRestoreWindow: false)
        XCTAssertTrue(reopened.ownsSessionPersistence)
        let snapshotCount = recorder.snapshots.count
        _ = reopened.openSystemTab(.history)
        XCTAssertGreaterThan(
            recorder.snapshots.count, snapshotCount,
            "Reopened window must own session persistence"
        )
    }

    func testUnrestorableSessionKeepsDefaultStartPage() throws {
        let suiteName = "io.actrium.tests.empty-restore.\(UUID().uuidString)"
        let preferences = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { preferences.removePersistentDomain(forName: suiteName) }

        let recorder = SessionRecorder()
        let viewModel = BrowserViewModel(
            realmPreferences: preferences,
            saveBrowserSession: recorder.save
        )
        defer { viewModel.invalidateRealmNavigationForWindowClose() }

        // Saved session contains only an unredeemed actr:// tab and an unsupported
        // scheme; neither can be restored on this device.
        viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(
                tabs: [
                    .init(id: UUID(), title: "Unredeemed Realm", address: "actr://realm.example/app-one"),
                    .init(id: UUID(), title: "Unsupported", address: "about:blank")
                ],
                activeTabIndex: 0
            )
        }

        XCTAssertEqual(viewModel.tabs.count, 1)
        let tab = try XCTUnwrap(viewModel.tabs.first)
        XCTAssertEqual(tab.systemTabType, .startPage)
        XCTAssertEqual(viewModel.currentTabId, tab.id)
        XCTAssertEqual(viewModel.actriumMode, .focus(tabId: tab.id))
        XCTAssertEqual(viewModel.tabSlotPositions[tab.id], 0)
        XCTAssertTrue(recorder.snapshots.isEmpty)
    }

    func testClosingLastTabInSecondaryWindowClosesOnlyThatWindow() throws {
        let recorder = SessionRecorder()
        let appDelegate = AppDelegate()
        let pageAddress = "https://primary.example/"

        let windowA = makeWindow(recorder: recorder)
        defer { windowA.viewModel.invalidateRealmNavigationForWindowClose() }
        appDelegate.registerWindowController(windowA)
        windowA.viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(
                tabs: [.init(id: UUID(), title: "Primary", address: pageAddress)],
                activeTabIndex: 0
            )
        }

        let windowB = makeWindow(recorder: recorder)
        appDelegate.assignSessionOwnership(to: windowB.viewModel, isLaunchRestoreWindow: false)
        appDelegate.registerWindowController(windowB)

        var windowAClosed = false
        var windowBClosed = false
        let originalAClose = windowA.onWindowClosed
        let originalBClose = windowB.onWindowClosed
        windowA.onWindowClosed = { closed in
            windowAClosed = true
            originalAClose?(closed)
        }
        windowB.onWindowClosed = { closed in
            windowBClosed = true
            originalBClose?(closed)
        }

        XCTAssertEqual(windowB.viewModel.tabs.count, 1)
        let onlyTabInB = try XCTUnwrap(windowB.viewModel.tabs.first)
        windowB.viewModel.closeTab(id: onlyTabInB.id)

        XCTAssertTrue(windowBClosed, "Closing the last tab in Window B must close Window B")
        XCTAssertFalse(windowAClosed, "Closing Window B's last tab must not close Window A")
        XCTAssertTrue(windowA.viewModel.ownsSessionPersistence)
        XCTAssertEqual(recorder.snapshots.last ?? [], [pageAddress])
    }

    func testClosingLastTabInOwnerWindowHandsOffSessionToSurvivingWindow() throws {
        let recorder = SessionRecorder()
        let appDelegate = AppDelegate()

        let windowA = makeWindow(recorder: recorder)
        appDelegate.registerWindowController(windowA)

        let windowB = makeWindow(recorder: recorder)
        defer { windowB.viewModel.invalidateRealmNavigationForWindowClose() }
        appDelegate.assignSessionOwnership(to: windowB.viewModel, isLaunchRestoreWindow: false)
        appDelegate.registerWindowController(windowB)
        let survivingURL = try XCTUnwrap(URL(string: "https://surviving.example/"))
        windowB.viewModel.tabs = [Tab(title: "Surviving", url: survivingURL)]
        windowB.viewModel.currentTabId = windowB.viewModel.tabs[0].id

        var windowAClosed = false
        var windowBClosed = false
        let originalAClose = windowA.onWindowClosed
        let originalBClose = windowB.onWindowClosed
        windowA.onWindowClosed = { closed in
            windowAClosed = true
            originalAClose?(closed)
        }
        windowB.onWindowClosed = { closed in
            windowBClosed = true
            originalBClose?(closed)
        }

        let onlyTabInA = try XCTUnwrap(windowA.viewModel.tabs.first)
        windowA.viewModel.closeTab(id: onlyTabInA.id)

        XCTAssertTrue(windowAClosed)
        XCTAssertFalse(windowBClosed, "Surviving Window B must remain open")
        XCTAssertTrue(windowB.viewModel.ownsSessionPersistence)
        XCTAssertEqual(recorder.snapshots.last ?? [], [survivingURL.absoluteString])
    }

    func testClosingLastTabInSoleWindowClosesWindowAndClearsSession() throws {
        let recorder = SessionRecorder()
        let appDelegate = AppDelegate()

        let windowA = makeWindow(recorder: recorder)
        appDelegate.registerWindowController(windowA)
        windowA.viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(
                tabs: [.init(id: UUID(), title: "Only", address: "https://only.example/")],
                activeTabIndex: 0
            )
        }

        var windowAClosed = false
        let originalAClose = windowA.onWindowClosed
        windowA.onWindowClosed = { closed in
            windowAClosed = true
            originalAClose?(closed)
        }

        let onlyTab = try XCTUnwrap(windowA.viewModel.tabs.first)
        windowA.viewModel.closeTab(id: onlyTab.id)

        XCTAssertTrue(windowAClosed)
        XCTAssertEqual(recorder.snapshots.last ?? [], [])
    }
}
