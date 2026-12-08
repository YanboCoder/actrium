import Foundation
import UIKit
import Combine
import ZIPFoundation
import CryptoKit
import ActriumCore
import Actr
import ActrBindings

private let logger = AppLogger.viewModel

private enum BrowserTabNotificationContract {
    static let tabId = RuntimeBridgeContract.tabId
    static let title = RuntimeBridgeContract.title
    static let icon = RuntimeBridgeContract.icon
    static let appUrl = RuntimeBridgeContract.appUrl
    static let systemTabType = "systemTabType"
    static let previousTabId = "previousTabId"
}

/// Actrium display mode - stored in ViewModel to survive view recreation
enum ActriumMode: Equatable {
    case overview
    case focus(tabId: UUID)

    var isInFocusMode: Bool {
        if case .focus = self { return true }
        return false
    }
}

@MainActor
class BrowserViewModel: ObservableObject {
    static weak var active: BrowserViewModel?
    private static let liveInstances = NSHashTable<BrowserViewModel>.weakObjects()

    /// Resolves the window's ViewModel that owns this exact Guest session.
    static func instance(containingTabId tabId: UUID, reloadNonce: Int? = nil) -> BrowserViewModel? {
        liveInstances.allObjects.first { viewModel in
            viewModel.tabs.contains { tab in
                tab.id == tabId && (reloadNonce == nil || tab.reloadNonce == reloadNonce)
            }
        }
    }

    @Published var tabs: [Tab] = [] {
        didSet {
            scheduleSaveTabs()
        }
    }
    @Published var currentTabId: UUID?
    // Default that all tabs are left-side panel visible; overrides are recorded only when user switching
    @Published private var leftPanelVisibility: [UUID: Bool] = [:]

    // MARK: - Persistence
    private let tabsKey = "persistedTabs"
    private let browserDataRepository = BrowserDataRepository.shared
    private var cancellables = Set<AnyCancellable>()

    /// Session-only capability decisions shared with native permission prompts.
    let capabilitySessionGrants = CapabilitySessionGrantStore.shared

    /// Persistence of shaking: when a high frequency of a change in attributes (title, red dot, collection, etc.) is triggered, combined with delayed saving
    private var saveTabsWorkItem: DispatchWorkItem?

    /// Current fullscreen tab ID (for iPhone only, excluding system tabs)
    @Published var fullscreenTabId: UUID?

    /// Mark next time. onDisappear Whether to skip the screenshot (if any)RN Pre-screened when exiting)
    var skipNextDisappearSnapshot = false

    // MARK: - Address / Navigation
    // The macOS shell owns a per-tab notion of back/forward; the iOS shell
    // mirrors it here so the Safari-style bottom bar can drive the same model.
    @Published var tabNavigationURLs: [UUID: [URL]] = [:]
    @Published var tabNavigationIndex: [UUID: Int] = [:]

    // MARK: - System Tabs (It's a separate management, not a blend. tabs Array)
    @Published var systemTabs: [SystemTabType: Tab] = [:]

    // MARK: - System Tab Management
    @Published var currentSystemTabType: SystemTabType? = nil
    /// Record system label type before opening global search, resume when closing search
    var previousSystemTabType: SystemTabType? = nil

    // MARK: - Tab Groups
    @Published var tabGroups: [TabGroup] = []

    /// Actrium display mode (Overview vs Focus)
    /// Stored here to survive view recreation when DevTools layout changes
    @Published var actriumMode: ActriumMode = .overview

    // MARK: - Grid Slot Position Management

    /// Tab ID → grid slot index mapping
    @Published var tabSlotPositions: [UUID: Int] = [:]

    /// Tab snapshots for overview mode
    @Published var tabSnapshots: [UUID: UIImage] = [:]

    /// Toolbar Actual height (from view measurements)
    @Published var toolbarHeight: CGFloat = 52 // Default value, updated in view

    // MARK: - Multiple Window mode (iPadOS)
    @Published var multipleWindowMode: Bool = false

    // MARK: - actr:// Realm navigation

    /// An actr:// navigation error presented as a SwiftUI alert.
    struct RealmLinkError: Identifiable {
        let id = UUID()
        let message: String
    }

    /// A rejected actr:// link, surfaced by the active window root in ContentView.
    @Published var realmLinkError: RealmLinkError?

    /// In-flight actr:// discovery navigations, keyed by the tab being replaced.
    /// Starting a new navigation (or closing the tab) cancels the previous one.
    private var realmNavigations: [UUID: (id: UUID, task: Task<Void, Never>)] = [:]
    /// Serializes invite redemption across tabs that share this installation's
    /// Realm client keys.
    private var inviteRedemptionTail: Task<RealmJoinService.VerifiedProfile, Error>?
    private var inviteRedemptionId: UUID?

    var currentTab: Tab? {
        guard let currentTabId = currentTabId else { return nil }
        return tabs.first(where: { $0.id == currentTabId })
    }

    init() {
        BrowserViewModel.active = self
        BrowserViewModel.liveInstances.add(self)

        // Route Realm Service events from the in-process bindings to the RN
        // module (the macOS shell routes them over XPC instead).
        RealmServiceBindings.shared.eventHandler = { tabId, event in
            RealmService.emit(event, tabId: tabId.uuidString)
        }
        RealmServiceBindings.shared.replyStreamHandler = { tabId, event in
            RealmService.emitReply(event, tabId: tabId.uuidString)
        }

        // First, try to load persisted tabs
        if loadPersistedTabs() {
            initializeSlotPositions()
            logger.notice("📦 [BrowserViewModel] Loaded \(self.tabs.count) A Protracted Tab")
            persistBrowserPageData()
            return
        }

        if restoreSharedBrowserSessionIfNeeded() {
            initializeSlotPositions()
            return
        }

        let defaultTab = Tab(
            title: TM.active.blackTab(),
            htmlContent: """
                <!DOCTYPE html>
                <html>
                ...
                </html>
                """,
            // 🟢 Trick: Give an empty script, force SwiftUI Think it's a... RN Tab
            // Even if it's like this. content Yes. HTMLIt'll be wrapped outside. RuntimeApp It's... RN Shells (Address Bar, etc.)
            unifiedScript: "/* welcome page shell */"
        )
        tabs.append(defaultTab)
        currentTabId = defaultTab.id

        // Initialize slot positions
        initializeSlotPositions()
    }

    private func persistBrowserPageData() {
        browserDataRepository.saveSession(tabs: tabs, currentTabId: currentTabId)
        browserDataRepository.saveBookmarkedTabs(tabs)
    }

    // MARK: - Tab Persistence

    /// Get the URL for the images directory
    private var imagesDirectoryURL: URL {
        let urls = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)
        let documentsURL = urls[0]
        let imagesURL = documentsURL.appendingPathComponent("images", isDirectory: true)

        // Create directory if it doesn't exist
        if !FileManager.default.fileExists(atPath: imagesURL.path) {
            do {
                try FileManager.default.createDirectory(at: imagesURL, withIntermediateDirectories: true)
            } catch {
                logger.error("❌ [BrowserViewModel] Could not create images Contents: \(error)")
            }
        }
        return imagesURL
    }

    /// Get the file URL for a tab snapshot
    private func snapshotURL(for tabId: UUID) -> URL {
        return imagesDirectoryURL.appendingPathComponent("\(tabId.uuidString).jpg")
    }

    /// Save a tab snapshot to disk — Thumbnails use lower compression quality to reduce disk occupancy
    private func saveSnapshot(_ image: UIImage, for tabId: UUID) {
        let fileURL = snapshotURL(for: tabId)
        // Thumbnail size is small,0.5 The compression quality is not significantly different in visual terms, but smaller in size.
        if let jpegData = image.jpegData(compressionQuality: 0.5) {
            do {
                try jpegData.write(to: fileURL)
                logger.debug("💾 [BrowserViewModel] Saved amplitude(Samples down): \(tabId.uuidString.prefix(8)), Size: \(jpegData.count) bytes")
            } catch {
                logger.error("❌ [BrowserViewModel] Failed to save the screenshot: \(error)")
            }
        }
    }

    /// Load a tab snapshot from disk — Drop samples after loading to ensure that memory copies remain thumbnails
    private func loadSnapshot(for tabId: UUID) -> UIImage? {
        let fileURL = snapshotURL(for: tabId)
        guard FileManager.default.fileExists(atPath: fileURL.path) else {
            return nil
        }
        do {
            let data = try Data(contentsOf: fileURL)
            if let image = UIImage(data: data) {
                // The disk may save an old full-resolution intercept and then return after the sample is down
                // Keep the width-to-square samples and avoid stretching
                return image.downsampled(toWidth: Self.snapshotTargetWidth)
            }
            return nil
        } catch {
            logger.error("❌ [BrowserViewModel] Loading the screenshot failed: \(error)")
            return nil
        }
    }

    /// Loading snapshots on demand: Read from disk when no snapshots are in memory.
    /// Memory Warning Recovery tabSnapshots , Card View onAppear Call this method to restore the thumbnail.
    func loadSnapshotIfNeeded(for tabId: UUID) {
        guard tabSnapshots[tabId] == nil else { return }
        if let snapshot = loadSnapshot(for: tabId) {
            tabSnapshots[tabId] = snapshot
        }
    }

    /// Delete a tab snapshot from disk
    private func deleteSnapshot(for tabId: UUID) {
        let fileURL = snapshotURL(for: tabId)
        if FileManager.default.fileExists(atPath: fileURL.path) {
            do {
                try FileManager.default.removeItem(at: fileURL)
                logger.debug("🗑️ [BrowserViewModel] Deleted: \(tabId.uuidString.prefix(8))")
            } catch {
                logger.error("❌ [BrowserViewModel] Failed to delete screenshot: \(error)")
            }
        }
    }

    /// Load persisted tabs from UserDefaults and create full Tab objects
    /// - Returns: true if tabs were loaded, false if no persisted data or error
    private func loadPersistedTabs() -> Bool {
        guard let data = UserDefaults.standard.data(forKey: tabsKey) else {
            logger.debug("📭 [BrowserViewModel] No persistent tab data found")
            return false
        }

        do {
            let persistedTabs = try JSONDecoder().decode([PersistedTab].self, from: data)
            guard !persistedTabs.isEmpty else {
                logger.debug("📭 [BrowserViewModel] Enduring Tab Data is empty")
                return false
            }

            // Convert PersistedTab to full Tab objects
            // actr:// tabs are not restored: their Realm Service binding and RN
            // view are gone after a restart, so restoring the shell would show
            // a dead tab. The user re-opens the link instead.
            self.tabs = persistedTabs.compactMap { persistedTab in
                if persistedTab.appUrl?.scheme?.lowercased() == "actr" { return nil }
                return Tab(
                    id: persistedTab.id,
                    title: persistedTab.title,
                    icon: persistedTab.icon,
                    url: persistedTab.appUrl,
                    appId: persistedTab.appId,
                    hasUnreadMessage: persistedTab.hasUnreadMessage,
                    isBookmarked: persistedTab.isBookmarked,
                    status: persistedTab.status,
                    scrollOffsets: persistedTab.scrollOffsets ?? [:]
                )
            }
            guard !tabs.isEmpty else {
                logger.debug("📭 [BrowserViewModel] Only actr:// tabs were persisted; starting fresh")
                return false
            }

            // Load snapshots for all tabs
            for tab in tabs {
                if let snapshot = loadSnapshot(for: tab.id) {
                    tabSnapshots[tab.id] = snapshot
                }
            }

            // Set current tab to first tab if available
            if let firstTab = self.tabs.first {
                self.currentTabId = firstTab.id
            }

            logger.notice("✅ [BrowserViewModel] Load successfully \(self.tabs.count) A Protracted Tab")
            return true
        } catch {
            logger.error("❌ [BrowserViewModel] Failed to load the Protracted Tab: \(error)")
            return false
        }
    }

    private func restoreSharedBrowserSessionIfNeeded() -> Bool {
        guard let restoredSession = browserDataRepository.loadSessionTabs() else {
            logger.debug("📭 [BrowserViewModel] There's nothing to recover. shared browser session")
            return false
        }

        tabs = restoredSession.tabs
        currentTabId = restoredSession.currentTabId ?? restoredSession.tabs.first?.id
        saveTabsWorkItem?.cancel()
        saveTabsWorkItem = nil
        savePersistedTabsOnly()

        logger.notice("✅ [BrowserViewModel] From shared browser session Restore \(self.tabs.count) Tab")
        return true
    }

    /// New Tab to Add List (for"Pop up first sheet, and then show in the list"(interactive)
    var pendingNewTab: Tab?

    @discardableResult
    func addNewTab(focus: Bool = true, deferAppend: Bool = false) -> Tab {
        logger.debug("🆕 Start New Tab...")

        // Create Default RN Tab (same as when application started)
        let newTab = Tab(
            title: TM.active.blackTab(),
            htmlContent: """
                <!DOCTYPE html>
                <html>
                ...
                </html>
                """,
            // 🟢 Trick: Give an empty script, force SwiftUI Think it's a... RN Tab
            // Even if it's like this. content Yes. HTMLIt'll be wrapped outside. RuntimeApp It's... RN Shells (Address Bar, etc.)
            unifiedScript: "/* welcome page shell */"
        )

        if deferAppend {
            // Delayed addition list: only record first pendingWait. sheet After popup append
            pendingNewTab = newTab
            currentTabId = newTab.id
        } else {
            tabs.append(newTab)
            tabSlotPositions[newTab.id] = tabs.count - 1
            currentTabId = newTab.id
        }

        // It's a caller's intention to decide whether to enter. Focus Mode (some) UI The scene is still in the air. Overview)
        if focus {
            actriumMode = .focus(tabId: newTab.id)
        }

        logger.notice(" New Tab Created: \(newTab.title), Location: \(deferAppend ? "pending" : "\(self.tabs.count - 1)")")

        NotificationCenter.default.post(
            name: .tabOpenedFromNative,
            object: nil,
            userInfo: tabOpenedUserInfo(for: newTab)
        )

        if !deferAppend {
            saveTabs()
        }
        return newTab
    }

    /// Will pending Add a new tab to the list
    func commitPendingNewTab() {
        guard let pending = pendingNewTab else { return }
        tabs.append(pending)
        tabSlotPositions[pending.id] = tabs.count - 1
        pendingNewTab = nil
        saveTabs()
    }

    /// Save tab snapshot when set — Deposition of samples stored and significantly reduced memory occupancy
    func setTabSnapshot(_ image: UIImage, for tabId: UUID) {
        // The card preview requires only small thumbnails, sampled by width, and maintains the original width ratio
        let thumbnail = image.downsampled(toWidth: Self.snapshotTargetWidth)
        tabSnapshots[tabId] = thumbnail
        // Copy of disk also saves the down-sampling version, and reduces I/O Volume
        saveSnapshot(thumbnail, for: tabId)
    }

    /// Scattered-down target width (@1x pt)
    /// iPhone Cards wide 344pt, iPad The card is wider.
    /// 400pt @1x Clear enough on two platforms, single memory protocol 50KB.
    static let snapshotTargetWidth: CGFloat = 400

    /// Open or get a system tab (History, Bookmarks, Settings)
    /// System tabs are managed separately from regular tabs
    /// Returns the system tab (creates if doesn't exist)
    @discardableResult
    func openSystemTab(
        _ type: SystemTabType,
        additionalProps: [String: Any]? = nil,
        replaceAdditionalProps: Bool = false
    ) -> Tab {
        // Comment in Chinese:login Yes. iPad End needs to be included in normal tabs The system,
        // Existing TabBar / currentTab / Focus Modes are all around tabs Work.
        // If you keep it on systemTabs, the login signer is created but the host is unable to focus and present correctly.
        if type == .login {
            if let existingTabIndex = tabs.firstIndex(where: { $0.systemTabType == type }) {
                var existingTab = tabs[existingTabIndex]
                if replaceAdditionalProps {
                    existingTab.additionalProps = additionalProps
                    existingTab.reloadNonce &+= 1
                    tabs[existingTabIndex] = existingTab
                } else if let additionalProps = additionalProps {
                    existingTab.additionalProps = additionalProps
                    existingTab.reloadNonce &+= 1
                    tabs[existingTabIndex] = existingTab
                }

                // Comment in Chinese: Unified switchToTab, replace the host's existing page sign to switch the notification and status sync link.
                switchToTab(id: existingTab.id)
                logger.debug("🔄 Return existing login tags: \(type.title)")
                return existingTab
            }

            let newTab = Tab(
                id: UUID(),
                title: type.title,
                systemTabType: type,
                backgroundColor: "#1e1e1e",
                additionalProps: additionalProps
            )
            tabs.append(newTab)
            tabSlotPositions[newTab.id] = tabs.count - 1
            logger.notice(" Created Login Tab: \(type.title)")

            NotificationCenter.default.post(
                name: .tabOpenedFromNative,
                object: nil,
                userInfo: tabOpenedUserInfo(for: newTab, systemTabType: type)
            )
            // Comment: Switch as soon as the new one is finished, guaranteed iPad End Selected,Focus Modes and RN The side events are consistent.
            switchToTab(id: newTab.id)
            return newTab
        }

        // Check if system tab already exists
        if var existingTab = systemTabs[type] {
            if replaceAdditionalProps {
                existingTab.additionalProps = additionalProps
                existingTab.reloadNonce &+= 1
                systemTabs[type] = existingTab
            } else if let additionalProps = additionalProps {
                existingTab.additionalProps = additionalProps
                // Pass. reloadNonce Driver RN remount, ensure that deep chain parameters are effective
                existingTab.reloadNonce &+= 1
                systemTabs[type] = existingTab
            }
            logger.debug("🔄 Return existing system tags: \(type.title)")
            return existingTab
        }

        // Create new system tab
        let newTab = Tab(
            id: UUID(),
            title: type.title,
            systemTabType: type,
            backgroundColor: "#1e1e1e",  // Dark background for system tabs
            additionalProps: additionalProps
        )
        systemTabs[type] = newTab
        logger.notice(" Created System Label: \(type.title)")

        // Send Notification To RN
        NotificationCenter.default.post(
            name: .tabOpenedFromNative,
            object: nil,
            userInfo: tabOpenedUserInfo(for: newTab, systemTabType: type)
        )

        return newTab
    }

    /// Reload system tab by incrementing reloadNonce
    func reloadSystemTab(_ type: SystemTabType) {
        guard var tab = systemTabs[type] else {
            logger.warning("⚠️ [reloadSystemTab] System tag does not exist: \(type.title)")
            return
        }

        logger.notice("🔄 [reloadSystemTab] Refresh System Label: \(type.title), reloadNonce: \(tab.reloadNonce) -> \(tab.reloadNonce + 1)")
        tab.reloadNonce &+= 1
        systemTabs[type] = tab
        objectWillChange.send()
    }

    private func tabIdUserInfo(_ tabId: UUID) -> [String: Any] {
        [BrowserTabNotificationContract.tabId: tabId.uuidString]
    }

    private func tabOpenedUserInfo(for tab: Tab, systemTabType: SystemTabType? = nil) -> [String: Any] {
        var userInfo: [String: Any] = [
            BrowserTabNotificationContract.tabId: tab.id.uuidString,
            BrowserTabNotificationContract.title: tab.title
        ]
        if let systemTabType {
            userInfo[BrowserTabNotificationContract.systemTabType] = systemTabType.rawValue
        }
        if let icon = tab.icon {
            userInfo[BrowserTabNotificationContract.icon] = icon
        }
        if let appUrl = tab.url?.absoluteString {
            userInfo[BrowserTabNotificationContract.appUrl] = appUrl
        }
        return userInfo
    }

    private func tabSwitchedUserInfo(tabId: UUID, previousTabId: UUID?) -> [String: Any] {
        var userInfo = tabIdUserInfo(tabId)
        if let previousTabId {
            userInfo[BrowserTabNotificationContract.previousTabId] = previousTabId.uuidString
        }
        return userInfo
    }

    private func tabUpdatedUserInfo(
        tabId: UUID,
        title: String?,
        icon: String?,
        appUrl: URL?
    ) -> [String: Any] {
        var userInfo = tabIdUserInfo(tabId)
        if let title {
            userInfo[BrowserTabNotificationContract.title] = title
        }
        if let icon {
            userInfo[BrowserTabNotificationContract.icon] = icon
        }
        if let appUrl = appUrl?.absoluteString {
            userInfo[BrowserTabNotificationContract.appUrl] = appUrl
        }
        return userInfo
    }

    func switchToTab(id: UUID) {
        let previousTabId = currentTabId
        let targetTab = tabs.first(where: { $0.id == id })

        if let tab = targetTab {
            logger.debug("🔄 Switch to Tab: \(tab.title)")
        }
        currentTabId = id
        // Ensure Actrium is in focus mode when switching tabs
        actriumMode = .focus(tabId: id)

        // Send Notification To RN
        NotificationCenter.default.post(
            name: .tabSwitchedFromNative,
            object: nil,
            userInfo: tabSwitchedUserInfo(tabId: id, previousTabId: previousTabId)
        )
        persistBrowserPageData()
    }

    static func isCapabilityPermissionRequestValid(
        tab: Tab?, expectedReloadNonce: Int, capability: String
    ) -> Bool {
        guard let tab, tab.reloadNonce == expectedReloadNonce else { return false }
        return tab.permissions.contains { declaration in
            capability == declaration || capability.hasPrefix(declaration + ".")
        }
    }

    /// Applies a user decision only to the Guest session that opened the prompt.
    @discardableResult
    func resolveCapabilityPermission(
        tabId: UUID, capability: String, granted: Bool, expectedReloadNonce: Int
    ) -> Bool {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }),
              Self.isCapabilityPermissionRequestValid(
                tab: tabs[index], expectedReloadNonce: expectedReloadNonce, capability: capability
              )
        else { return false }
        let snapshot = capabilitySessionGrants.recordDecision(
            tabId: tabId,
            capability: capability,
            granted: granted
        )
        tabs[index].capabilityRevision = snapshot.revision
        return true
    }

    func closeTab(id: UUID) {
        // Cancel any in-flight actr:// navigation for this tab and tear down
        // its Realm Service binding (stops the ActrNode).
        realmNavigations.removeValue(forKey: id)?.task.cancel()
        RealmServiceBindings.shared.remove(id)
        capabilitySessionGrants.clear(tabId: id)
        GuestFileImportModule.discardCachedFiles(forTab: id)

        // Cleans up caches View
        ActriumReactNativeHost.shared.removeViewForTab(tabId: id)

        // Clean up the snapshot.
        tabSnapshots.removeValue(forKey: id)
        deleteSnapshot(for: id)

        // Get the slot position of the tab being closed
        guard let closedPosition = tabSlotPositions[id] else {
            logger.warning(" Cannot find tab slot position")
            return
        }

        // If this is the last tab
        if tabs.count == 1 {
            logger.debug("📱 Close Last Tab")
            currentTabId = nil
        }

        // Switch to the adjacent label if the current tab is closed
        if currentTabId == id {
            // Cellular side does not switch to adjacent label
            if UIDevice.current.userInterfaceIdiom == .phone {
                currentTabId = nil
            } else if let index = tabs.firstIndex(where: { $0.id == id }) {
                var nextTabId: UUID? = nil
                if index > 0 {
                    nextTabId = tabs[index - 1].id
                } else if index < tabs.count - 1 {
                    nextTabId = tabs[index + 1].id
                }

                if let nextId = nextTabId {
                    // If you're in Focus mode, close the current tab Auto-to-neighborship after tab It's... Focus Mode
                    if actriumMode.isInFocusMode {
                        switchToTab(id: nextId)
                    } else {
                        currentTabId = nextId
                    }
                }
            }
        }

        // Remove Tab
        tabs.removeAll(where: { $0.id == id })
        saveTabs()

        // Remove the location map of this tab
        tabSlotPositions.removeValue(forKey: id)

        // Reorganization position: reduce all positions larger than the deleted position1
        for tabId in tabs.map({ $0.id }) {
            if let position = tabSlotPositions[tabId], position > closedPosition {
                tabSlotPositions[tabId] = position - 1
            }
        }

        logger.debug("🗑️ Close Tab, Location \(closedPosition)Remaining \(self.tabs.count) Tab")

        // Send Notification To RN
        NotificationCenter.default.post(
            name: .tabClosedFromNative,
            object: nil,
            userInfo: tabIdUserInfo(id)
        )

        if tabs.isEmpty, UIDevice.current.userInterfaceIdiom != .phone {
            logger.debug("🚪 Close last tab, switch to OverView Mode")
            actriumMode =  .overview
        }
    }

    func reorderTab(fromIndex source: Int, toIndex destination: Int) {
        guard source >= 0, source < tabs.count,
              destination >= 0, destination <= tabs.count,
              source != destination else { return }

        let movedTab = tabs.remove(at: source)
        let insertIndex = destination > source ? destination - 1 : destination
        tabs.insert(movedTab, at: insertIndex)

        logger.debug("🔄 Tab Reorder: From Index \(source) Move To \(insertIndex)")

        // Send Notification To RN
        let orderedTabIds = tabs.map { $0.id.uuidString }
        NotificationCenter.default.post(
            name: .tabsReorderedFromNative,
            object: nil,
            userInfo: ["tabIds": orderedTabIds]
        )

        saveTabs()
    }

    /// Save tabs to UserDefaults (only essential fields) — Save Now
    /// For structural change only (additions/deletions) Tab, reorder, etc.) , change properties please use scheduleSaveTabs()
    func saveTabs() {
        // Cancel the shivering tasks to be performed and avoid duplication of preservation
        saveTabsWorkItem?.cancel()
        saveTabsWorkItem = nil

        savePersistedTabsOnly()
        persistBrowserPageData()
    }

    private func savePersistedTabsOnly() {
        let persistedTabs = tabs.map { PersistedTab(from: $0) }
        do {
            let data = try JSONEncoder().encode(persistedTabs)
            UserDefaults.standard.set(data, forKey: tabsKey)

            logger.debug("💾 [BrowserViewModel] Saved \(persistedTabs.count) Tab")
        } catch {
            logger.error("❌ [BrowserViewModel] Failed to save tab: \(error)")
        }
    }

    /// Divelproof saving:2 Multiple calls in seconds are only last time.
    /// Apply to HF properties changes (titles, red dots, collections, etc.) to avoid each change triggering disk I/O.
    func scheduleSaveTabs() {
        saveTabsWorkItem?.cancel()
        let workItem = DispatchWorkItem { [weak self] in
            self?.saveTabs()
        }
        saveTabsWorkItem = workItem
        DispatchQueue.main.asyncAfter(deadline: .now() + 2.0, execute: workItem)
    }

    // MARK: - Unread Status

    /// Clear Assigned tab Unread Red Point Status
    func clearUnread(for tabId: UUID) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }),
              tabs[index].hasUnreadMessage else { return }
        tabs[index].hasUnreadMessage = false
        scheduleSaveTabs()
    }

    /// Merges one or more scroll-container snapshots without replacing other
    /// containers. The tabs didSet drives the existing debounced persistence.
    func updateScrollOffsets(_ offsets: [String: TabScrollOffset], for tabId: UUID) {
        guard !offsets.isEmpty,
              let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        var merged = tabs[index].scrollOffsets
        for (containerId, offset) in offsets {
            merged[containerId] = offset
        }
        guard merged != tabs[index].scrollOffsets else { return }
        tabs[index].scrollOffsets = merged
    }

    // MARK: - Memory Pressure Handling

    /// Automatically recover resources when warning is stored in the system:
    /// 1. Release all inactive Tab It's... RootView(Maximity memory consumption, per approximately 40MB)
    /// 2. Release a copy of the snapshot memory (a copy of the disk is retained, the label list is loaded from the disk as necessary when rolling)
    func handleMemoryWarning() {
        let activeTabId = currentTabId
        var releasedCount = 0

        // 1. Release all inactive Tab It's... RootView
        for tab in tabs where tab.id != activeTabId {
            ActriumReactNativeHost.shared.removeViewForTab(tabId: tab.id)
            releasedCount += 1
        }

        // 2. Release a copy of the snapshot memory (reduced disk copy, loaded as required)
        let snapshotCount = tabSnapshots.count
        tabSnapshots.removeAll()

        // Immediate sustainability to ensure data security
        saveTabs()

        logger.warning("⚠️ [BrowserViewModel] Memory Warning Recovery: Release \(releasedCount) A backstage. RootViewClear \(snapshotCount) Memory Snapshot")
    }

    // MARK: - Tab Group Management

    /// Create a new tab group
    @discardableResult
    func createGroup(name: String = "", color: TabGroupColor = .gray) -> TabGroup {
        let group = TabGroup(name: name, color: color)
        tabGroups.append(group)
        logger.debug("📁 Create New Group: \(group.id), Name: \(name.isEmpty ? "(No name)" : name)")
        return group
    }

    /// Move a tab to a specific index in the tabs array
    /// - Parameters:
    ///   - tabId: The tab to move
    ///   - toIndex: The target index (will be clamped to valid range)
    func moveTab(tabId: UUID, toIndex: Int) {
        guard let fromIndex = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        guard fromIndex != toIndex else { return }

        let tab = tabs.remove(at: fromIndex)
        let targetIndex = min(max(0, toIndex), tabs.count)
        tabs.insert(tab, at: targetIndex)
        logger.debug("📍 Tab Move: \(tab.title) From Location \(fromIndex) Present. \(targetIndex)")
    }

    /// Move a tab to a specific position and optionally change its group
    /// - Parameters:
    ///   - tabId: The tab to move
    ///   - toIndex: Target index in the tabs array
    ///   - groupId: New group ID (nil to ungroup)
    func moveTabToPosition(tabId: UUID, toIndex: Int, groupId: UUID?) {
        guard let fromIndex = tabs.firstIndex(where: { $0.id == tabId }) else { return }

        let oldGroupId = tabs[fromIndex].groupId

        // Update group membership
        tabs[fromIndex].groupId = groupId

        // Move to new position
        let tab = tabs.remove(at: fromIndex)
        let targetIndex = min(max(0, toIndex), tabs.count)
        tabs.insert(tab, at: targetIndex)

        logger.debug("📍 Tab Move: \(tab.title) To Location \(targetIndex), Group: \(groupId?.uuidString ?? "None")")

        // Clean up old empty group if needed
        if let oldId = oldGroupId, oldId != groupId {
            cleanupEmptyGroup(oldId)
        }
    }

    /// Insert a tab received from another window (cross-window drag)
    func insertTabFromCrossWindow(_ tab: Tab, at index: Int, groupId: UUID?) {
        var newTab = tab
        newTab.groupId = groupId

        let targetIndex = min(max(0, index), tabs.count)
        tabs.insert(newTab, at: targetIndex)
        tabSlotPositions[newTab.id] = tabs.count - 1
        currentTabId = newTab.id

        logger.notice(" Insert across Window Tab: \(newTab.title) To Location \(targetIndex), Group: \(groupId?.uuidString ?? "None")")
    }

    /// Remove a tab by ID (used for cross-window drag source cleanup)
    func removeTabById(_ tabId: UUID) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        let tab = tabs[index]
        let oldGroupId = tab.groupId

        tabs.remove(at: index)
        capabilitySessionGrants.clear(tabId: tabId)
        GuestFileImportModule.discardCachedFiles(forTab: tabId)
        tabSlotPositions.removeValue(forKey: tabId)

        // Update current tab if needed
        if currentTabId == tabId {
            currentTabId = tabs.first?.id
        }

        // Clean up empty group
        if let oldId = oldGroupId {
            cleanupEmptyGroup(oldId)
        }

        logger.debug("🗑️ Remove across Window Tab: \(tab.title)")
    }

    /// Calculate the index for inserting a tab into a group at a specific child position
    /// - Parameters:
    ///   - groupId: The target group
    ///   - childIndex: Position within the group's children (NSOutlineView child index)
    /// - Returns: The absolute index in the tabs array
    func indexForInsertingIntoGroup(groupId: UUID, atChildIndex childIndex: Int) -> Int {
        let groupTabs = tabs.enumerated().filter { $0.element.groupId == groupId }
        if childIndex >= groupTabs.count {
            // Insert at end of group
            if let lastGroupTab = groupTabs.last {
                return lastGroupTab.offset + 1
            }
        } else if childIndex >= 0 && childIndex < groupTabs.count {
            // Insert before the child at childIndex
            return groupTabs[childIndex].offset
        }
        // Fallback: find first tab of this group
        return tabs.firstIndex(where: { $0.groupId == groupId }) ?? tabs.count
    }

    /// Calculate the index for inserting at root level (ungrouped)
    /// - Parameter rootChildIndex: The child index at root level (from NSOutlineView)
    /// - Returns: The absolute index in the tabs array
    func indexForInsertingAtRoot(atChildIndex rootChildIndex: Int) -> Int {
        let organized = tabsOrganizedByGroups()
        var currentIndex = 0

        for (i, groupData) in organized.enumerated() {
            if i == rootChildIndex {
                return currentIndex
            }
            currentIndex += groupData.tabs.count
        }

        // Insert at end
        return tabs.count
    }

    /// Add a tab to a group
    func addTabToGroup(tabId: UUID, groupId: UUID) {
        guard let tabIndex = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        tabs[tabIndex].groupId = groupId
        logger.debug("📁 Tab \(tabId) Add Group \(groupId)")
    }

    /// Remove a tab from its group
    func removeTabFromGroup(tabId: UUID) {
        guard let tabIndex = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        let oldGroupId = tabs[tabIndex].groupId
        tabs[tabIndex].groupId = nil
        logger.debug("📁 Tab \(tabId) From Group \(String(describing: oldGroupId)) Remove")

        // Clean up empty groups
        if let groupId = oldGroupId {
            cleanupEmptyGroup(groupId)
        }
    }

    /// Delete a group (removes all tabs from the group but keeps the tabs)
    func deleteGroup(groupId: UUID) {
        // Remove all tabs from this group
        for i in tabs.indices {
            if tabs[i].groupId == groupId {
                tabs[i].groupId = nil
            }
        }
        // Remove the group
        tabGroups.removeAll { $0.id == groupId }
        logger.debug("🗑️ Group \(groupId) Deleted")
    }

    /// Close all tabs in a group
    /// - Parameters:
    ///   - groupId: The group to close
    ///   - historyVM: Optional HistoryViewModel to record the closed group for restore
    func closeGroup(groupId: UUID, historyVM: HistoryViewModel? = nil) {
        guard let group = tabGroups.first(where: { $0.id == groupId }) else { return }
        let tabsToClose = tabs.filter { $0.groupId == groupId }

        // Record to history before closing
        if let historyVM = historyVM {
            historyVM.recordClosedGroup(group, tabs: tabsToClose)
        }

        for tab in tabsToClose {
            closeTab(id: tab.id)
        }
        // Remove the group
        tabGroups.removeAll { $0.id == groupId }
        logger.debug("🗑️ Group \(groupId) And all of it. Tab Closed")
    }

    /// Restore a group from history
    func restoreGroup(from historyGroup: HistoryGroup) {
        // Create a new group with the same properties
        let newGroup = createGroup(name: historyGroup.name, color: historyGroup.color)

        // Restore each tab in the group
        for historyTab in historyGroup.tabs {
            if let appURL = historyTab.appURL {
                // Import the ACTR package
                importActrPackageToGroup(from: appURL, groupId: newGroup.id)
            }
        }

        logger.debug("♻️ Grouping resumed: \(historyGroup.name.isEmpty ? "Unnamed" : historyGroup.name) Organisation \(historyGroup.tabs.count) individual Tab")
    }

    /// Import ACTR package and add to a specific group
    private func importActrPackageToGroup(from fileURL: URL, groupId: UUID) {
        let resolvedURL = fileURL.standardizedFileURL
        guard FileManager.default.fileExists(atPath: resolvedURL.path) else {
            logger.error(" Not found .actr Documents:\(resolvedURL.path)")
            return
        }

        // Check if it's a directory (dev mode) or archive
        var isDirectory: ObjCBool = false
        FileManager.default.fileExists(atPath: resolvedURL.path, isDirectory: &isDirectory)

        let rootDir: URL
        var tempDir: URL? = nil

        if isDirectory.boolValue {
            // Directory mode - use directly
            rootDir = resolvedURL
            tempDir = nil
        } else {
            // Package archive mode - extract to temp
            let temp = FileManager.default.temporaryDirectory
                .appendingPathComponent("actr-\(UUID().uuidString)", isDirectory: true)
            do {
                try FileManager.default.createDirectory(at: temp, withIntermediateDirectories: true)
                try unzipActrPackage(archive: resolvedURL, to: temp)
            } catch {
                logger.error(" [restoreGroup] .actr Loading failed:\(error.localizedDescription)")
                return
            }
            rootDir = temp
            tempDir = temp
        }

        // Mark as read to silence "written to, but never read" warnings.
        if tempDir != nil { }

        do {
            let manifestInfo = try readPackageManifest(fromRoot: rootDir)
            let tabTitle = manifestInfo.name ?? resolvedURL.deletingPathExtension().lastPathComponent

            let guestScript = readGuestScript(fromRoot: rootDir)
            var unifiedScript: String? = nil
            if let unifiedFileName = manifestInfo.unifiedScript {
                unifiedScript = readScript(fromRoot: rootDir, fileName: unifiedFileName)
            }

            var leftPanelScript: String? = nil
            var rightPanelScript: String? = nil
            if let leftFileName = manifestInfo.leftPanelScript {
                leftPanelScript = readScript(fromRoot: rootDir, fileName: leftFileName)
            }
            if let rightFileName = manifestInfo.rightPanelScript {
                rightPanelScript = readScript(fromRoot: rootDir, fileName: rightFileName)
            }

            // Create tab with groupId
            let newTab = Tab(
                title: tabTitle,
                url: resolvedURL,
                appId: manifestInfo.appId,
                groupId: groupId,
                guestScript: guestScript,
                leftPanelScript: leftPanelScript,
                rightPanelScript: rightPanelScript,
                unifiedScript: unifiedScript,
                guestExtractedPath: rootDir.path,
                guestEntry: manifestInfo.unifiedScript,
                contractName: manifestInfo.contractName,
                contractVersion: manifestInfo.contractVersion,
                permissions: manifestInfo.permissions,
                leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible
            )
            tabs.append(newTab)
            tabSlotPositions[newTab.id] = tabs.count - 1
            leftPanelVisibility[newTab.id] = newTab.leftPanelDefaultVisible
            logger.notice(" [restoreGroup] Loaded .actr To Group: \(tabTitle)")

        } catch {
            logger.error(" [restoreGroup] .actr Loading failed:\(error.localizedDescription)")
        }
    }

    /// Update group properties
    func updateGroup(groupId: UUID, name: String? = nil, color: TabGroupColor? = nil, isCollapsed: Bool? = nil) {
        guard let index = tabGroups.firstIndex(where: { $0.id == groupId }) else { return }
        if let name = name {
            tabGroups[index].name = name
        }
        if let color = color {
            tabGroups[index].color = color
        }
        if let isCollapsed = isCollapsed {
            tabGroups[index].isCollapsed = isCollapsed
        }
        logger.debug("📝 Group \(groupId) Updated")
    }

    /// Toggle group collapsed state
    func toggleGroupCollapsed(groupId: UUID) {
        guard let index = tabGroups.firstIndex(where: { $0.id == groupId }) else { return }
        tabGroups[index].isCollapsed.toggle()
        logger.debug("📁 Group \(groupId) Collapse Status: \(self.tabGroups[index].isCollapsed)")
    }

    /// Get group for a tab
    func group(for tabId: UUID) -> TabGroup? {
        guard let tab = tabs.first(where: { $0.id == tabId }),
              let groupId = tab.groupId else { return nil }
        return tabGroups.first { $0.id == groupId }
    }

    /// Get all tabs in a group
    func tabs(in groupId: UUID) -> [Tab] {
        return tabs.filter { $0.groupId == groupId }
    }

    /// Get tabs organized by group while maintaining original tab order
    /// Groups appear at the position of their first member tab
    func tabsOrganizedByGroups() -> [TabGroupWithTabs] {
        var result: [TabGroupWithTabs] = []
        var processedGroupIds: Set<UUID> = []
        var currentUngroupedTabs: [Tab] = []

        for tab in tabs {
            if let groupId = tab.groupId {
                // Flush any pending ungrouped tabs first
                if !currentUngroupedTabs.isEmpty {
                    result.append(TabGroupWithTabs(group: nil, tabs: currentUngroupedTabs))
                    currentUngroupedTabs = []
                }

                // If this is the first tab of this group, add the whole group
                if !processedGroupIds.contains(groupId) {
                    processedGroupIds.insert(groupId)
                    if let group = tabGroups.first(where: { $0.id == groupId }) {
                        // Get all tabs in this group (maintaining their relative order)
                        let groupTabs = tabs.filter { $0.groupId == groupId }
                        result.append(TabGroupWithTabs(group: group, tabs: groupTabs))
                    }
                }
                // Skip - already added with group
            } else {
                // Ungrouped tab - collect them
                currentUngroupedTabs.append(tab)
            }
        }

        // Flush remaining ungrouped tabs
        if !currentUngroupedTabs.isEmpty {
            result.append(TabGroupWithTabs(group: nil, tabs: currentUngroupedTabs))
        }

        return result
    }

    /// Clean up empty group (called after removing a tab from a group)
    private func cleanupEmptyGroup(_ groupId: UUID) {
        let hasTabsInGroup = tabs.contains { $0.groupId == groupId }
        if !hasTabsInGroup {
            tabGroups.removeAll { $0.id == groupId }
            logger.debug("🧹 Empty Group \(groupId) Automatically deleted")
        }
    }

    /// Create a group from selected tabs
    func createGroupFromTabs(_ tabIds: [UUID], name: String = "", color: TabGroupColor = .gray) {
        let group = createGroup(name: name, color: color)
        for tabId in tabIds {
            addTabToGroup(tabId: tabId, groupId: group.id)
        }
    }

    // MARK: - Grid Slot Position Methods

    /// Initialize slot positions for all tabs
    func initializeSlotPositions() {
        for (index, tab) in tabs.enumerated() {
            tabSlotPositions[tab.id] = index
        }
        logger.debug("📍 Initialized slot positions: \(self.tabs.count) tabs")
    }

    /// Swap slot positions between two tabs
    func swapSlotPositions(tabId1: UUID?, tabId2: UUID?) {
        guard let id1 = tabId1, let id2 = tabId2 else {
            logger.warning(" Cannot swap: need two valid tab IDs")
            return
        }

        guard let index1 = tabs.firstIndex(where: { $0.id == id1 }),
              let index2 = tabs.firstIndex(where: { $0.id == id2 }) else {
            logger.warning(" Cannot swap: tab not found in tabs array")
            return
        }

        // Switch tabs Location of elements in array
        tabs.swapAt(index1, index2)

        // Synchronize Update slot positions
        if let pos1 = tabSlotPositions[id1], let pos2 = tabSlotPositions[id2] {
            tabSlotPositions[id1] = pos2
            tabSlotPositions[id2] = pos1
        } else {
            // slot positions Re-initiation when missing
            initializeSlotPositions()
        }

        logger.debug("🔄 Swapped tabs at indices: \(index1) ↔ \(index2)")
    }

    /// Get tabs sorted by their slot position
    func tabsSortedBySlotPosition() -> [(tab: Tab, position: Int)] {
        return tabs.compactMap { tab in
            guard let position = tabSlotPositions[tab.id] else { return nil }
            return (tab, position)
        }.sorted { $0.position < $1.position }
    }

    func updateCurrentTabTitle(_ title: String) {
        updateCurrentTabInfo(title: title, icon: nil, appUrl: nil)
    }

    /// Update current tab info (title, icon, appUrl)
    func updateCurrentTabInfo(title: String? = nil, icon: String? = nil, appUrl: URL? = nil) {
        guard let currentTabId = currentTabId,
              let index = tabs.firstIndex(where: { $0.id == currentTabId }) else { return }

        if let title = title {
            tabs[index].title = title
        }
        if let icon = icon {
            tabs[index].icon = icon
        }
        if let appUrl = appUrl {
            tabs[index].url = appUrl
            // RN reported a settled address: keep the shell's back/forward stack
            // in step with what the page actually loaded.
            recordVisitedURL(appUrl, for: currentTabId)
        }

        // Send Notification To RN
        NotificationCenter.default.post(
            name: .tabUpdatedFromNative,
            object: nil,
            userInfo: tabUpdatedUserInfo(
                tabId: currentTabId,
                title: title,
                icon: icon,
                appUrl: appUrl
            )
        )

        scheduleSaveTabs()
    }

    func closeOtherTabs(keepTabId: UUID) {
        let tabsToClose = tabs.filter { $0.id != keepTabId }
        for tab in tabsToClose {
            closeTab(id: tab.id)
        }
    }

    func closeCurrentTab() {
        guard let id = currentTabId else { return }
        closeTab(id: id)
    }

    /// Reload the current tab by re-reading its source .actr package
    func reloadCurrentTab() {
        guard let id = currentTabId,
              let index = tabs.firstIndex(where: { $0.id == id }) else {
            logger.warning("⚠️ [reloadCurrentTab] Cannot Refresh: No Current tab")
            return
        }

        logger.notice("🔄 [reloadCurrentTab] Start Refresh tab: \(self.tabs[index].title), reloadNonce: \(self.tabs[index].reloadNonce)")

        // If there is no source URL, only add reloadNonce Force RN Remount
        guard let sourceURL = tabs[index].url else {
            logger.notice("🔄 [reloadCurrentTab] Unsourced URL, only mandatory RN remount")
            tabs[index].reloadNonce &+= 1
            objectWillChange.send()
            return
        }

        logger.debug("🔄 [reloadCurrentTab] It's a source. URLReread package")

        // Re-read the .actr package
        let resolvedURL = sourceURL.standardizedFileURL
        guard FileManager.default.fileExists(atPath: resolvedURL.path) else {
            logger.error(" [reloadCurrentTab] Source file does not exist:\(resolvedURL.path)")
            return
        }

        // Check if it's a directory (dev mode) or archive
        var isDirectory: ObjCBool = false
        FileManager.default.fileExists(atPath: resolvedURL.path, isDirectory: &isDirectory)

        let rootDir: URL

        if isDirectory.boolValue {
            // Directory mode - use directly
            rootDir = resolvedURL
        } else {
            // Package archive mode - extract to temp
            let tempDir = FileManager.default.temporaryDirectory
                .appendingPathComponent("actr-\(UUID().uuidString)", isDirectory: true)
            do {
                try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
                try unzipActrPackage(archive: resolvedURL, to: tempDir)
            } catch {
                logger.error(" [reloadCurrentTab] Depression failed:\(error.localizedDescription)")
                return
            }
            rootDir = tempDir
        }

        do {
            let manifestInfo = try readPackageManifest(fromRoot: rootDir)

            // Read scripts
            var unifiedScript: String? = nil
            if let unifiedFileName = manifestInfo.unifiedScript {
                unifiedScript = readScript(fromRoot: rootDir, fileName: unifiedFileName)
            }

            var leftPanelScript: String? = nil
            var rightPanelScript: String? = nil
            if let leftFileName = manifestInfo.leftPanelScript {
                leftPanelScript = readScript(fromRoot: rootDir, fileName: leftFileName)
            }
            if let rightFileName = manifestInfo.rightPanelScript {
                rightPanelScript = readScript(fromRoot: rootDir, fileName: rightFileName)
            }

            let guestScript = readGuestScript(fromRoot: rootDir)

            // Update the tab in place
            tabs[index].unifiedScript = unifiedScript
            tabs[index].leftPanelScript = leftPanelScript
            tabs[index].rightPanelScript = rightPanelScript
            tabs[index].guestScript = guestScript
            tabs[index].guestExtractedPath = rootDir.path
            tabs[index].guestEntry = manifestInfo.unifiedScript
            tabs[index].appId = manifestInfo.appId
            tabs[index].contractName = manifestInfo.contractName
            tabs[index].contractVersion = manifestInfo.contractVersion
            tabs[index].permissions = manifestInfo.permissions
            tabs[index].leftPanelDefaultVisible = manifestInfo.leftPanelDefaultVisible
            tabs[index].rightPanelDefaultVisible = manifestInfo.rightPanelDefaultVisible
            leftPanelVisibility[tabs[index].id] = manifestInfo.leftPanelDefaultVisible

            if let name = manifestInfo.name {
                tabs[index].title = name
            }

            logger.notice(" [reloadCurrentTab] Refresh finished: \(self.tabs[index].title)")

            // Add Refresh nonce,Alarm RN Side remount
            tabs[index].reloadNonce &+= 1

            // Force UI update by triggering objectWillChange
            objectWillChange.send()

        } catch {
            logger.error(" [reloadCurrentTab] Synchronising: \(error.localizedDescription)")
        }
    }

    // MARK: - Per-Tab Left Panel Visibility

    func isLeftPanelVisible(for tabId: UUID?) -> Bool {
        guard let id = tabId else { return true }
        return leftPanelVisibility[id] ?? false
    }

    func toggleLeftPanelForCurrentTab() {
        // Focus Use in Mode focus tabId, or use currentTabId
        let id: UUID
        if case .focus(let focusTabId) = actriumMode {
            id = focusTabId
        } else if let currentId = currentTabId {
            id = currentId
        } else {
            logger.warning(" [toggleLeftPanel] Could not close temporary folder: %s tab, cannot be switched")
            return
        }

        var visibility = leftPanelVisibility
        let current = visibility[id] ?? true
        visibility[id] = !current
        leftPanelVisibility = visibility  // Revalue the entire dictionary to ensure that it triggers @Published
        logger.debug("🔄 [toggleLeftPanel] Tab \(id.uuidString.prefix(8)) Left Panel: \(current) -> \(!current)")
    }

    // MARK: - .actr Apply Load

    /// From Local .actr Package to create a new tab and load basic information
    func importACTRPackage(from fileURL: URL) {
        let resolvedURL = fileURL.standardizedFileURL
        guard FileManager.default.fileExists(atPath: resolvedURL.path) else {
            logger.error(" Not found .actr Documents:\(resolvedURL.path)")
            return
        }

        // Check if it's a directory (dev mode) or archive
        var isDirectory: ObjCBool = false
        FileManager.default.fileExists(atPath: resolvedURL.path, isDirectory: &isDirectory)

        let rootDir: URL

        if isDirectory.boolValue {
            // Directory mode - use directly
            rootDir = resolvedURL
        } else {
            // Package archive mode - extract to temp
            let tempDir = FileManager.default.temporaryDirectory
                .appendingPathComponent("actr-\(UUID().uuidString)", isDirectory: true)
            do {
                try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
                try unzipActrPackage(archive: resolvedURL, to: tempDir)
            } catch {
                logger.error(" .actr Loading failed:\(error.localizedDescription)")
                return
            }
            rootDir = tempDir
        }

        do {
            let manifestInfo = try readPackageManifest(fromRoot: rootDir)
            let tabTitle = manifestInfo.name ?? resolvedURL.deletingPathExtension().lastPathComponent

            // Read guest Script
            let guestScript = readGuestScript(fromRoot: rootDir)

            // v2.0: Read Priority unified script (Single Engine Structure)
            var unifiedScript: String? = nil
            if let unifiedFileName = manifestInfo.unifiedScript {
                unifiedScript = readScript(fromRoot: rootDir, fileName: unifiedFileName)
                logger.notice(" [BrowserViewModel] From manifest.toml Read unified: \(unifiedFileName), Script exists: \(unifiedScript != nil)")
            }

            // From manifest.toml Read Panel Script File Name
            var leftPanelScript: String? = nil
            var rightPanelScript: String? = nil

            if let leftFileName = manifestInfo.leftPanelScript {
                leftPanelScript = readScript(fromRoot: rootDir, fileName: leftFileName)
                logger.debug("🔍 [BrowserViewModel] From manifest.toml Read leftPanel: \(leftFileName), Script exists: \(leftPanelScript != nil)")
            }

            if let rightFileName = manifestInfo.rightPanelScript {
                rightPanelScript = readScript(fromRoot: rootDir, fileName: rightFileName)
                logger.debug("🔍 [BrowserViewModel] From manifest.toml Read rightPanel: \(rightFileName), Script exists: \(rightPanelScript != nil)")
            }

            // v2.0: Use Priority Single Engine Structure
            if let unified = unifiedScript {
                logger.debug("🚀 [BrowserViewModel] Use Single Engine Structure (unified bundle)")
                appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    unifiedScript: unified,
                    guestExtractedPath: rootDir.path,
                    guestEntry: manifestInfo.unifiedScript,
                    contractName: manifestInfo.contractName,
                    contractVersion: manifestInfo.contractVersion,
                    permissions: manifestInfo.permissions,
                    capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                    leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                    rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible
                )
            }
            // Legacy: Double Engine Structure
            else if leftPanelScript != nil || rightPanelScript != nil {
                logger.debug("🔄 [BrowserViewModel] Use Legacy Double Engine Structure")
                appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    leftPanelScript: leftPanelScript,
                    rightPanelScript: rightPanelScript,
                    contractName: manifestInfo.contractName,
                    contractVersion: manifestInfo.contractVersion,
                    permissions: manifestInfo.permissions,
                    capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                    leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                    rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible
                )
            } else if let script = guestScript {
                // Old architecture: one compatible guest.js
                logger.debug("🔄 [BrowserViewModel] Use compatible mode (guestScript)")
                appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    guestScript: script,
                    contractName: manifestInfo.contractName,
                    contractVersion: manifestInfo.contractVersion,
                    permissions: manifestInfo.permissions,
                    capabilityManifestJSON: manifestInfo.capabilityManifestJSON
                )
            } else {
                // No script, display application information page
                let html = renderACTRInfoHTML(
                    name: manifestInfo.name ?? "Unknown App",
                    version: manifestInfo.version ?? "0.0.0",
                    description: manifestInfo.description ?? "No description provided.",
                    sourcePath: resolvedURL.path
                )
                appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    htmlContent: html
                )
            }
        } catch {
            logger.error(" .actr Loading failed:\(error.localizedDescription)")
            let fallbackHTML = renderACTRInfoHTML(
                name: resolvedURL.deletingPathExtension().lastPathComponent,
                version: "unknown",
                description: "Loading failed:\(error.localizedDescription)",
                sourcePath: resolvedURL.path
            )
            appendRuntimeTab(
                title: resolvedURL.deletingPathExtension().lastPathComponent,
                sourceURL: resolvedURL,
                htmlContent: fallbackHTML
            )
        }
    }

    /// Async version of importACTRPackage - runs file I/O on background thread
    /// Call this from background thread, it will dispatch UI updates to main thread
    /// Import a package off the calling thread's cooperative pool and apply the
    /// resulting tab update on the main actor. When `replacingTabId` is set
    /// (the actr:// discovery funnel) the originating tab is updated in place
    /// and every failure throws — the caller presents it via
    /// `presentRealmLinkError` instead of rendering fallback HTML.
    private func importACTRPackageAsync(
        from fileURL: URL,
        replacingTabId: UUID? = nil,
        realmAddress: URL? = nil,
        recordsHistory: Bool = true,
        checkCurrent: (@MainActor () throws -> Void)? = nil,
        requireSignature: Bool = false,
        additionalTrustedKeys: [Data] = []
    ) async throws {
        let resolvedURL = fileURL.standardizedFileURL
        guard FileManager.default.fileExists(atPath: resolvedURL.path) else {
            logger.error(" Not found .actr Documents:\(resolvedURL.path)")
            if replacingTabId != nil { throw CocoaError(.fileNoSuchFile) }
            return
        }

        // Check if it's a directory (dev mode) or archive
        var isDirectory: ObjCBool = false
        FileManager.default.fileExists(atPath: resolvedURL.path, isDirectory: &isDirectory)

        let rootDir: URL

        if isDirectory.boolValue {
            // Directory mode - use directly
            rootDir = resolvedURL
        } else {
            // Package archive mode - extract to temp
            let tempDir = FileManager.default.temporaryDirectory
                .appendingPathComponent("actr-\(UUID().uuidString)", isDirectory: true)
            do {
                try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
                try unzipActrPackage(archive: resolvedURL, to: tempDir)
            } catch {
                logger.error(" .actr Loading failed:\(error.localizedDescription)")
                if replacingTabId != nil { throw error }
                return
            }
            rootDir = tempDir
        }

        do {
            let manifestInfo = try readPackageManifest(
                fromRoot: rootDir,
                requireSignature: requireSignature,
                additionalTrustedKeys: additionalTrustedKeys
            )
            let tabTitle = manifestInfo.name ?? resolvedURL.deletingPathExtension().lastPathComponent

            let guestScript = readGuestScript(fromRoot: rootDir)

            var unifiedScript: String? = nil
            if let unifiedFileName = manifestInfo.unifiedScript {
                unifiedScript = readScript(fromRoot: rootDir, fileName: unifiedFileName)
            }

            var leftPanelScript: String? = nil
            var rightPanelScript: String? = nil
            if let leftFileName = manifestInfo.leftPanelScript {
                leftPanelScript = readScript(fromRoot: rootDir, fileName: leftFileName)
            }
            if let rightFileName = manifestInfo.rightPanelScript {
                rightPanelScript = readScript(fromRoot: rootDir, fileName: rightFileName)
            }

            try await MainActor.run {
                try checkCurrent?()
                if let unified = unifiedScript {
                    self.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: resolvedURL,
                        appId: manifestInfo.appId,
                        unifiedScript: unified,
                        guestExtractedPath: rootDir.path,
                        guestEntry: manifestInfo.unifiedScript,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions,
                        capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                        leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                        rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible,
                        replacingTabId: replacingTabId,
                        realmAddress: realmAddress,
                        recordsHistory: recordsHistory
                    )
                } else if leftPanelScript != nil || rightPanelScript != nil {
                    self.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: resolvedURL,
                        appId: manifestInfo.appId,
                        leftPanelScript: leftPanelScript,
                        rightPanelScript: rightPanelScript,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions,
                        capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                        leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                        rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible,
                        replacingTabId: replacingTabId,
                        realmAddress: realmAddress,
                        recordsHistory: recordsHistory
                    )
                } else if let script = guestScript {
                    self.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: resolvedURL,
                        appId: manifestInfo.appId,
                        guestScript: script,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions,
                        capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                        replacingTabId: replacingTabId,
                        realmAddress: realmAddress,
                        recordsHistory: recordsHistory
                    )
                } else {
                    let html = self.renderACTRInfoHTML(
                        name: manifestInfo.name ?? "Unknown App",
                        version: manifestInfo.version ?? "0.0.0",
                        description: manifestInfo.description ?? "No description provided.",
                        sourcePath: resolvedURL.path
                    )
                    self.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: resolvedURL,
                        appId: manifestInfo.appId,
                        htmlContent: html,
                        replacingTabId: replacingTabId,
                        realmAddress: realmAddress,
                        recordsHistory: recordsHistory
                    )
                }
            }
        } catch {
            logger.error(" .actr Loading failed:\(error.localizedDescription)")
            if replacingTabId != nil { throw error }
            await MainActor.run {
                let fallbackHTML = self.renderACTRInfoHTML(
                    name: resolvedURL.deletingPathExtension().lastPathComponent,
                    version: "unknown",
                    description: "Loading failed:\(error.localizedDescription)",
                    sourcePath: resolvedURL.path
                )
                self.appendRuntimeTab(
                    title: resolvedURL.deletingPathExtension().lastPathComponent,
                    sourceURL: resolvedURL,
                    htmlContent: fallbackHTML
                )
            }
        }
    }

    /// Load from development directory (not packaged .actr)
    /// Used for hot-reload development workflow and bookmark/history loading
    func loadFromDevDirectory(_ directoryURL: URL) {
        guard FileManager.default.fileExists(atPath: directoryURL.path) else {
            logger.error(" Can not get folder: %s: %s\(directoryURL.path)")
            return
        }

        do {
            let manifestInfo = try readPackageManifest(fromRoot: directoryURL)
            let tabTitle = manifestInfo.name ?? directoryURL.lastPathComponent
            logger.debug("📂 [loadFromDevDirectory] Load Development Directory: \(tabTitle)")

            let guestScript = readGuestScript(fromRoot: directoryURL)

            var unifiedScript: String? = nil
            if let unifiedFileName = manifestInfo.unifiedScript {
                unifiedScript = readScript(fromRoot: directoryURL, fileName: unifiedFileName)
                logger.notice(" [loadFromDevDirectory] Read unified: \(unifiedFileName), Length: \(unifiedScript?.count ?? 0)")
            }

            var leftPanelScript: String? = nil
            var rightPanelScript: String? = nil
            if let leftFileName = manifestInfo.leftPanelScript {
                leftPanelScript = readScript(fromRoot: directoryURL, fileName: leftFileName)
                logger.notice(" [loadFromDevDirectory] Read leftPanel: \(leftFileName), Length: \(leftPanelScript?.count ?? 0)")
            }
            if let rightFileName = manifestInfo.rightPanelScript {
                rightPanelScript = readScript(fromRoot: directoryURL, fileName: rightFileName)
                logger.notice(" [loadFromDevDirectory] Read rightPanel: \(rightFileName), Length: \(rightPanelScript?.count ?? 0)")
            }

            // Update UI on main thread
            DispatchQueue.main.async { [weak self] in
                if let unified = unifiedScript {
                    self?.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: directoryURL,
                        appId: manifestInfo.appId,
                        unifiedScript: unified,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions,
                        leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                        rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible
                    )
                } else if leftPanelScript != nil || rightPanelScript != nil {
                    self?.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: directoryURL,
                        appId: manifestInfo.appId,
                        leftPanelScript: leftPanelScript,
                        rightPanelScript: rightPanelScript,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions,
                        leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                        rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible
                    )
                } else if let script = guestScript {
                    self?.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: directoryURL,
                        appId: manifestInfo.appId,
                        guestScript: script,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions
                    )
                } else {
                    logger.warning(" [loadFromDevDirectory] No script file found")
                }
            }
        } catch {
            logger.error(" Development directory load failed:\(error.localizedDescription)")
        }
    }

    private func appendRuntimeTab(
        title: String,
        sourceURL: URL,
        appId: String? = nil,
        htmlContent: String? = nil,
        guestScript: String? = nil,
        leftPanelScript: String? = nil,
        rightPanelScript: String? = nil,
        unifiedScript: String? = nil,
        guestExtractedPath: String? = nil,
        guestEntry: String? = nil,
        contractName: String? = nil,
        contractVersion: Int? = nil,
        permissions: [String] = [],
        capabilityManifestJSON: String? = nil,
        leftPanelDefaultVisible: Bool = false,
        rightPanelDefaultVisible: Bool = false,
        replacingTabId: UUID? = nil,
        realmAddress: URL? = nil,
        recordsHistory: Bool = true
    ) {
        // Same-tab replace (actr:// discovery funnel): update the originating
        // tab in place so the address bar replaces instead of a second tab
        // appearing. Falls through to append when the tab is gone.
        if let replacingTabId,
           let index = tabs.firstIndex(where: { $0.id == replacingTabId }) {
            let previousRuntimeFingerprint = RuntimeInstancePool.canonicalFingerprint(
                tabs[index].runtimeFingerprint
            )
            // A replacement is a new Guest session even though the tab ID is
            // retained. Old grants and view state must not cross that boundary.
            capabilitySessionGrants.clear(tabId: replacingTabId)
            tabs[index].capabilityRevision = capabilitySessionGrants.snapshot(for: replacingTabId).revision
            GuestFileImportModule.discardCachedFiles(forTab: replacingTabId)
            tabs[index].scrollOffsets = [:]
            tabs[index].title = title
            tabs[index].url = realmAddress ?? sourceURL
            tabs[index].appId = appId
            tabs[index].htmlContent = htmlContent
            tabs[index].systemTabType = nil
            tabs[index].guestScript = guestScript
            tabs[index].leftPanelScript = leftPanelScript
            tabs[index].rightPanelScript = rightPanelScript
            tabs[index].unifiedScript = unifiedScript
            tabs[index].guestExtractedPath = guestExtractedPath
            tabs[index].guestEntry = guestEntry
            tabs[index].contractName = contractName
            tabs[index].contractVersion = contractVersion
            tabs[index].permissions = permissions
            tabs[index].capabilityManifestJSON = capabilityManifestJSON
            tabs[index].leftPanelDefaultVisible = leftPanelDefaultVisible
            tabs[index].rightPanelDefaultVisible = rightPanelDefaultVisible
            tabs[index].status = .alive
            tabs[index].reloadNonce &+= 1
            let replacementRuntimeFingerprint = RuntimeInstancePool.canonicalFingerprint(
                tabs[index].runtimeFingerprint
            )
            if previousRuntimeFingerprint != replacementRuntimeFingerprint {
                // The changed root identity recreates the UIView and rebinds it.
                ActriumReactNativeHost.shared.removeViewForTab(tabId: replacingTabId)
            }
            // Equal fingerprints retain the RootView and its pool binding;
            // reloadNonce still starts the replacement Guest through new props.
            leftPanelVisibility[tabs[index].id] = leftPanelDefaultVisible
            currentTabId = tabs[index].id
            actriumMode = .focus(tabId: tabs[index].id)
            if let realmAddress, recordsHistory {
                recordVisitedURL(realmAddress, for: replacingTabId)
            }
            logger.notice(" Loaded .actr (replaced tab): \(title)")
            return
        }

        let newTab = Tab(
            title: title,
            url: realmAddress ?? sourceURL,
            appId: appId,
            htmlContent: htmlContent,
            guestScript: guestScript,
            leftPanelScript: leftPanelScript,
            rightPanelScript: rightPanelScript,
            unifiedScript: unifiedScript,
            guestExtractedPath: guestExtractedPath,
            capabilityManifestJSON: capabilityManifestJSON,
            guestEntry: guestEntry,
            contractName: contractName,
            contractVersion: contractVersion,
            permissions: permissions,
            leftPanelDefaultVisible: leftPanelDefaultVisible,
            rightPanelDefaultVisible: rightPanelDefaultVisible
        )
        tabs.append(newTab)
        currentTabId = newTab.id
        tabSlotPositions[newTab.id] = tabs.count - 1
        leftPanelVisibility[newTab.id] = leftPanelDefaultVisible

        // Automatically enter Focus Mode
        actriumMode = .focus(tabId: newTab.id)

        logger.notice(" Loaded .actr: \(title)")

        if let unified = unifiedScript {
            logger.debug("  ├─ Unified script (Single Engine): \(unified.count) Bytes")
            logger.debug("  ├─ Default for left panel\(leftPanelDefaultVisible ? "Show" : "Hide")")
            logger.debug("  └─ Default for right panel\(rightPanelDefaultVisible ? "Show" : "Hide")")
        } else if let leftScript = leftPanelScript {
            logger.debug("  ├─ Left Panel Script (Legacy): \(leftScript.count) Bytes")
            if let rightScript = rightPanelScript {
                logger.debug("  ├─ Right Extension Panel Script (Legacy): \(rightScript.count) Bytes")
                logger.debug("  └─ Default for right panel\(rightPanelDefaultVisible ? "Show" : "Hide")")
            }
        }

        NotificationCenter.default.post(
            name: .tabOpenedFromNative,
            object: nil,
            userInfo: tabOpenedUserInfo(for: newTab)
        )
    }

    private func unzipActrPackage(archive: URL, to destination: URL) throws {
        let fileManager = FileManager.default

        if !fileManager.fileExists(atPath: destination.path) {
            try fileManager.createDirectory(
                at: destination,
                withIntermediateDirectories: true
            )
        }

        try fileManager.unzipItem(
            at: archive,
            to: destination
        )
    }

    private func readPackageManifest(
        fromRoot root: URL,
        requireSignature: Bool = false,
        additionalTrustedKeys: [Data] = []
    ) throws -> ActrPackageManifestInfo {
        try ActrPackageManifestReader.read(
            fromRoot: root,
            requireSignature: requireSignature,
            additionalTrustedKeys: additionalTrustedKeys
        )
    }

    /// Universal script reading method
    private func readScript(fromRoot root: URL, fileName: String) -> String? {
        let fm = FileManager.default

        // If fileName Include path (e. g.) "dist/unified-app.js") Directly spell-read
        if fileName.contains("/") {
            let fullPath = root.appendingPathComponent(fileName)
            if let script = try? String(contentsOf: fullPath, encoding: .utf8) {
                logger.notice(" I found it. \(fileName): \(fullPath.path)")
                return script
            }
        }

        // First look in root directory
        if let direct = try? fm.contentsOfDirectory(at: root, includingPropertiesForKeys: nil).first(where: { $0.lastPathComponent == fileName }) {
            if let script = try? String(contentsOf: direct, encoding: .utf8) {
                logger.notice(" I found it. \(fileName): \(direct.path)")
                return script
            }
        }

        // If root directory is not available, recursively search
        if let enumerator = fm.enumerator(at: root, includingPropertiesForKeys: nil) {
            for case let fileURL as URL in enumerator {
                if fileURL.lastPathComponent == fileName {
                    if let script = try? String(contentsOf: fileURL, encoding: .utf8) {
                        logger.notice(" I found it. \(fileName): \(fileURL.path)")
                        return script
                    }
                }
            }
        }

        return nil
    }

    /// Read guest.js (Backward compatibility)
    private func readGuestScript(fromRoot root: URL) -> String? {
        return readScript(fromRoot: root, fileName: "guest.js")
    }

    private func renderACTRInfoHTML(name: String, version: String, description: String, sourcePath: String) -> String {
        """
        <!DOCTYPE html>
        <html>
        <head>
            <meta charset="utf-8">
            <meta name="viewport" content="width=device-width, initial-scale=1.0">
            <style>
                body {
                    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, Oxygen, Ubuntu, Cantarell, sans-serif;
                    padding: 32px;
                    color: #e6e8ee;
                    margin: 0;
                    min-height: 100vh;
                    background: linear-gradient(135deg, #0f172a 0%, #111827 50%, #0b1220 100%);
                }
                .card {
                    max-width: 860px;
                    margin: 0 auto;
                    padding: 28px;
                    background: rgba(255, 255, 255, 0.04);
                    border: 1px solid rgba(255, 255, 255, 0.08);
                    border-radius: 16px;
                    box-shadow: 0 15px 50px rgba(0,0,0,0.35);
                    backdrop-filter: blur(10px);
                }
                h1 { margin: 0 0 12px 0; font-size: 28px; letter-spacing: -0.02em; }
                .meta { color: #9ca3af; margin-bottom: 18px; }
                .pill { display: inline-block; padding: 6px 10px; margin-right: 8px;
                        border-radius: 10px; background: rgba(96, 165, 250, 0.12); color: #bfdbfe; font-size: 12px; }
                .desc { line-height: 1.6; color: #d1d5db; margin-bottom: 20px; }
                .path { font-family: 'Menlo', 'SFMono-Regular', ui-monospace, monospace;
                        background: rgba(255,255,255,0.05); padding: 10px 12px; border-radius: 10px; }
            </style>
        </head>
        <body>
            <div class="card">
                <h1>🧩 \(name)</h1>
                <div class="meta">
                    <span class="pill">version \(version)</span>
                    <span class="pill">ACTR package</span>
                </div>
                <div class="desc">\(description)</div>
                <div class="path">\(sourcePath)</div>
            </div>
        </body>
        </html>
        """
    }
}

// MARK: - Address / Navigation (Safari-style bottom bar)

extension BrowserViewModel {
    /// Addresses visited by a tab, oldest first.
    func navigationURLs(for tabId: UUID) -> [URL] {
        tabNavigationURLs[tabId] ?? []
    }

    func canGoBack(for tabId: UUID?) -> Bool {
        guard let tabId else { return false }
        return (tabNavigationIndex[tabId] ?? 0) > 0
    }

    func canGoForward(for tabId: UUID?) -> Bool {
        guard let tabId, let urls = tabNavigationURLs[tabId] else { return false }
        return (tabNavigationIndex[tabId] ?? 0) < urls.count - 1
    }

    /// Records the address a tab settled on. Consecutive duplicates are folded
    /// so reloading a page does not grow the back stack, and walking back then
    /// loading a new address truncates the forward stack — the same model the
    /// macOS shell uses.
    func recordVisitedURL(_ url: URL, for tabId: UUID) {
        var urls = tabNavigationURLs[tabId] ?? []
        let index = tabNavigationIndex[tabId] ?? -1
        if index >= 0, index < urls.count, urls[index] == url { return }
        if index < urls.count - 1 {
            urls.removeSubrange((index + 1)...)
        }
        urls.append(url)
        tabNavigationURLs[tabId] = urls
        tabNavigationIndex[tabId] = urls.count - 1
    }

    func goBack() {
        guard let tabId = currentTabId, canGoBack(for: tabId) else { return }
        let index = (tabNavigationIndex[tabId] ?? 0) - 1
        applyNavigationEntry(at: index, for: tabId)
    }

    func goForward() {
        guard let tabId = currentTabId, canGoForward(for: tabId) else { return }
        let index = (tabNavigationIndex[tabId] ?? 0) + 1
        applyNavigationEntry(at: index, for: tabId)
    }

    /// Resolves address-bar input the way the macOS shell does: a URL or a bare
    /// host loads in the current tab, anything else becomes a search.
    func submitAddress(_ input: String) {
        let trimmed = input.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }

        // actr:// links and bare ri_ invites take the Realm discovery funnel;
        // resolveAddress would misclassify actr:// as a plain custom-scheme URL.
        if let route = RealmLinkRouter.route(trimmed) {
            openRealmRoute(route)
            return
        }

        guard let url = Self.resolveAddress(trimmed), let tabId = currentTabId else {
            // Not an address: hand the text to the built-in search surface, the
            // same route the existing search field uses.
            let _ = openSystemTab(.globalSearch)
            NotificationCenter.default.post(
                name: .searchInputChangedFromNative,
                object: nil,
                userInfo: ["inputText": trimmed]
            )
            return
        }

        recordVisitedURL(url, for: tabId)
        applyNavigationEntry(at: tabNavigationIndex[tabId] ?? 0, for: tabId)
    }

    /// What the address pill shows: the settled address, else the page title.
    func addressDisplayText(for tab: Tab) -> String {
        if let url = tab.url, !url.absoluteString.isEmpty {
            return url.absoluteString
        }
        return tab.title
    }

    static func resolveAddress(_ input: String) -> URL? {
        // Only a scheme that actually carries a host loads directly.
        // URL(string:) parses "localhost:8080" with host-as-scheme, so a bare
        // scheme match must not return that input unchanged; it falls through
        // to the host branch below.
        if let url = URL(string: input), let scheme = url.scheme?.lowercased() {
            if scheme == "http" || scheme == "https" {
                return url
            }
            // A custom scheme is still an address when it carries a real host
            // (an app link, for instance); scheme-only parses have none.
            if let components = URLComponents(url: url, resolvingAgainstBaseURL: false),
               let host = components.host, !host.isEmpty {
                return url
            }
        }

        // A bare host, host:port or host/path. Probing the input under
        // "https://" through URLComponents validates the whole shape and
        // exposes the port, which the dot-only heuristic cannot see. A bare
        // host needs a dot ("example.com") or an explicit port
        // ("localhost:8080"); a single word is search text, not a host.
        guard !input.contains(" "), !input.contains("@"),
              let probe = URLComponents(string: "https://\(input)"),
              let host = probe.host, !host.isEmpty,
              host.contains(".") || probe.port != nil
        else { return nil }
        return probe.url
    }

    private func applyNavigationEntry(at index: Int, for tabId: UUID) {
        guard let urls = tabNavigationURLs[tabId],
              index >= 0, index < urls.count,
              let tabIndex = tabs.firstIndex(where: { $0.id == tabId }) else { return }

        let url = urls[index]
        if let route = RealmLinkRouter.route(url.absoluteString) {
            guard case .address(let address) = route else { return }
            // A Realm address is only the durable navigation key. Replay the
            // verified discovery path to restore its Front and Service binding;
            // the existing history entry and index are reused on success.
            openRealmAddress(
                address,
                replacingTabId: tabId,
                recordsHistory: false,
                historyIndex: index
            )
            return
        }
        // A regular history navigation supersedes any Realm replay in flight.
        realmNavigations.removeValue(forKey: tabId)?.task.cancel()
        tabNavigationIndex[tabId] = index
        tabs[tabIndex].url = url

        // RN consumes the same `onTabUpdated` event it already handles for
        // title/icon, so no new bridge event is required.
        NotificationCenter.default.post(
            name: .tabUpdatedFromNative,
            object: nil,
            userInfo: tabUpdatedUserInfo(tabId: tabId, title: nil, icon: nil, appUrl: url)
        )
        scheduleSaveTabs()
    }
}

// MARK: - Tab snapshots

extension BrowserViewModel {
    /// Captures the tab's own content view, mirroring the macOS shell: the
    /// renderer surface is captured at its own bounds with no cropping, and the
    /// card scales the image to fit. Returns false when the tab has no live
    /// view yet, in which case the previous snapshot is left in place.
    @discardableResult
    func captureTabSnapshot(for tabId: UUID) -> Bool {
        guard let view = ActriumReactNativeHost.shared.cachedViewForTab(tabId: tabId),
              view.bounds.width > 0,
              view.bounds.height > 0 else {
            return false
        }

        let renderer = UIGraphicsImageRenderer(bounds: view.bounds)
        let image = renderer.image { _ in
            view.drawHierarchy(in: view.bounds, afterScreenUpdates: false)
        }
        setTabSnapshot(image, for: tabId)
        return true
    }
}

// MARK: - Display names

extension BrowserViewModel {
    /// Titles a blank tab may carry. The label used to be localized, so tabs
    /// saved by earlier builds still hold the retired localized wording; the
    /// shell now names them in English, matching the macOS shell, which does
    /// not translate it. The literals below are match data for those persisted
    /// titles, not UI copy, so they cannot live in a locale resource.
    private static let blankTabTitles: Set<String> = [
        "New Tab",
        // cjk-allow: retired Simplified/Traditional Chinese titles persisted tabs may still carry
        "新页签", "新分頁",
        // cjk-allow: retired Japanese/Korean titles persisted tabs may still carry
        "新規タブ", "새 탭",
        // language-allow: retired Spanish/Russian/French titles persisted tabs may still carry
        "Nueva pestaña", "Новая вкладка", "Nouvel onglet"
    ]

    /// Name to show for a tab: never the retired localized "new tab" wording.
    func displayTitle(for tab: Tab) -> String {
        Self.blankTabTitles.contains(tab.title) ? TM.active.blackTab() : tab.title
    }
}

// MARK: - Realm navigation (actr:// links)

/// iOS port of the macOS actr:// discovery funnel, linearized: no ACTR
/// Discovery page, no local .actr.alt instances, no deferred links, no
/// installed-Profile fast path, no local-Front approvals, no open-realm join
/// sheet, and no CapabilityPermissionStore (a synthesized snapshot stands in;
/// see RealmCapabilitySnapshot). The trust funnel itself — authority pins,
/// Realm Profile verification, invite redemption, Front digest + manifest
/// signature verification — is identical to macOS.
extension BrowserViewModel {
    /// Entry point from `submitAddress`: route an actr:// address or a bare
    /// `ri_` invite into the Realm funnel, creating a shell tab to replace
    /// when no tab is selected.
    func openRealmRoute(_ route: RealmRoute) {
        if currentTabId == nil {
            addNewTab(focus: true)
        }
        switch route {
        case .invite(let code):
            do {
                let address = try RealmJoinService.address(forInvite: code)
                openRealmAddress(address, inviteText: code)
            } catch {
                presentRealmLinkError(error)
            }
        case .address(let address):
            openRealmAddress(address)
        }
    }

    /// Strips the one-time invite out of the link before anything is stored,
    /// parses the address, and kicks off discovery. The invite never reaches
    /// the tab URL, history, or the persisted session.
    private func openRealmAddress(
        _ input: String,
        inviteText: String? = nil,
        replacingTabId: UUID? = nil,
        recordsHistory: Bool = true,
        historyIndex: Int? = nil
    ) {
        do {
            guard let linkAddress = ActrLinkInvite.strippingInviteArgs(from: input) else {
                throw RealmServiceError(message: "The Realm address is invalid.")
            }
            let info = try ActriumCore.parseActrUri(
                uri: linkAddress, installationId: InstallationIdProvider.getOrCreate()
            )
            guard inviteText == nil || !info.isLocal else {
                throw RealmServiceError(message: "Local Realms do not accept invitations.")
            }
            // Local .actr.alt instances are a macOS surface and are not ported.
            guard !info.isLocal else {
                throw RealmServiceError(message: "Local Realm instances are not supported on this platform.")
            }
            let invite = inviteText.map(RealmJoinService.Invite.explicit)
                ?? ActrLinkInvite.invite(from: input).map(RealmJoinService.Invite.sharedLink)
            guard let realmId = info.realmId,
                  let address = URL(string: linkAddress),
                  let discoveryURL = info.discoveryUrl,
                  let url = URL(string: discoveryURL),
                  let tabId = replacingTabId ?? currentTabId else { return }
            let realmDisplay = info.serial.map { "\($0).\(realmId)@\(info.domain)" }
                ?? "\(realmId)@\(info.domain)"
            logger.notice("🔗 [openRealmAddress] Resolved actr:// link: \(realmDisplay)")
            discoverAuthority(
                url: url, domain: info.domain, realmId: realmId, address: address,
                title: realmDisplay, replacingTabId: tabId, invite: invite,
                recordsHistory: recordsHistory, historyIndex: historyIndex
            )
        } catch {
            logger.warning("⚠️ [openRealmAddress] actr:// input rejected: \(error)")
            presentRealmLinkError(error)
        }
    }

    /// Realm discovery (verification-funnel layer 1) followed by Realm
    /// Profile discovery (layer 2): fetch the authority descriptor, validate
    /// it, then fetch and verify the Realm Profile it points to. Admission
    /// (invite redemption or confirmed membership) gates package acquisition:
    /// the archive digest is compared against the profile's authenticated
    /// `packageSha256` and the manifest signature is verified with the
    /// publisher keys from the profile funnel before the package is cached,
    /// imported in the originating tab (same-tab replace) and its publisher
    /// keys pinned for restart restore.
    private func discoverAuthority(
        url: URL,
        domain: String,
        realmId: String,
        address: URL,
        title: String,
        replacingTabId: UUID,
        invite: RealmJoinService.Invite? = nil,
        recordsHistory: Bool = true,
        historyIndex: Int? = nil
    ) {
        let navigationId = UUID()
        realmNavigations.removeValue(forKey: replacingTabId)?.task.cancel()
        let realmName = "\(realmId)@\(domain)"
        let reservations = PendingRealmInvites.shared
        if let invite { reservations.register(navigationId, code: invite.code, for: realmName) }
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            defer {
                reservations.cancelBeforeExchange(navigationId)
                if self.realmNavigations[replacingTabId]?.id == navigationId {
                    self.realmNavigations.removeValue(forKey: replacingTabId)
                }
            }
            @MainActor func checkCurrent() throws {
                try Task.checkCancellation()
                guard self.realmNavigations[replacingTabId]?.id == navigationId,
                      self.tabs.contains(where: { $0.id == replacingTabId })
                else { throw CancellationError() }
            }
            var candidateBinding: RealmServiceBinding?
            defer {
                // Stop the replacement when it never got attached; a successful
                // attach clears the candidate and makes this a no-op.
                if let candidateBinding {
                    Task { await candidateBinding.stop() }
                }
            }
            do {
                // ① Authority descriptor: GET https://<domain>/.well-known/actr.
                let data = try await Self.fetchBoundedDocument(
                    from: url,
                    insecureMessage: "The authority information was served over an insecure connection."
                )
                guard let body = String(data: data, encoding: .utf8) else {
                    throw RealmServiceError(message: "The authority information is not valid text.")
                }
                try checkCurrent()
                let authority = try RealmProfileStore.acceptPinnedAuthority(
                    body: body,
                    domain: domain,
                    realmName: realmName,
                    preferences: .standard,
                    fallbackPins: readRealmTrust(.authority, name: domain)
                )
                try saveRealmTrust(authority.pinsJson, .authority, name: domain)
                let descriptor = authority.descriptor
                logger.notice("🌐 [discoverAuthority] Authority accepted for \(domain): keys sequence=\(descriptor.keysSequence)")

                // ② Realm Profile: GET <realms_href>/<realm_id>.
                var profilePath = descriptor.appsHref
                if profilePath.hasSuffix("/") { profilePath.removeLast() }
                profilePath += "/\(realmId)"
                guard let profileURL = URL(string: profilePath) else {
                    throw RealmServiceError(message: "The Realm Profile location is invalid.")
                }
                var verifiedUpdate: AppProfileUpdateInfo?
                @MainActor func validateProfile(_ data: Data) throws {
                    guard let document = String(data: data, encoding: .utf8) else {
                        throw CoreError.AppProfileInvalid(message: "The Realm Profile is not valid text.")
                    }
                    guard let pinned = RealmProfileStore.pinnedAuthority(for: realmName, preferences: .standard),
                          try self.readRealmTrust(.authority, name: domain) == pinned.pins
                    else { throw CancellationError() }
                    verifiedUpdate = try ActriumCore.acceptAppProfileUpdate(
                        body: document, realmName: realmName, signingKeysJson: pinned.signedKeys,
                        previousStateJson: self.readRealmTrust(.profile, name: realmName),
                        authorityPinsJson: pinned.pins, installedProfileJson: nil
                    )
                }

                var admission: RealmJoinService.VerifiedProfile
                do {
                    admission = try await RealmJoinService.resolveProfile(
                        at: profileURL, realmName: realmName, signingKeysJSON: descriptor.signingKeysJson,
                        preferences: .standard,
                        fetch: {
                            try await Self.fetchBoundedDocument(
                                from: $0,
                                insecureMessage: "The Realm Profile was served over an insecure connection."
                            )
                        },
                        checkCurrent: {
                            try checkCurrent()
                            guard try self.readRealmTrust(.authority, name: domain) == authority.pinsJson
                            else { throw CancellationError() }
                        },
                        validateProfile: validateProfile
                    )
                } catch CoreError.RealmRetired(let name) {
                    if let retired = verifiedUpdate, retired.profile == nil {
                        try? saveRealmTrust(retired.stateJson, .profile, name: realmName)
                    }
                    presentRealmLinkError(CoreError.RealmRetired(message: name))
                    return
                }
                guard let initial = verifiedUpdate, initial.profile != nil else { return }
                try saveRealmTrust(initial.stateJson, .profile, name: realmName)
                @MainActor func profileIsCurrent() throws -> Bool {
                    guard let verifiedUpdate,
                          realmNavigations[replacingTabId]?.id == navigationId,
                          RealmProfileStore.isCurrent(admission.accepted, preferences: .standard),
                          try readRealmTrust(.authority, name: domain) == authority.pinsJson,
                          try readRealmTrust(.profile, name: realmName) == verifiedUpdate.stateJson
                    else { return false }
                    return true
                }

                // ③ Admission: invite redemption, confirmed membership, or fail.
                // Open-realm self-join (joinOpenRealm) is not ported; an open
                // Realm without an invite reports the same "invite required"
                // surface as a closed one.
                if let invite {
                    admission = try await redeemQueuedInvite(
                        admission, invite: invite, load: navigationId, checkCurrent: checkCurrent,
                        validateProfile: { current in
                            // A competing navigation may have advanced the accepted
                            // Profile while the invite was waiting for its turn.
                            try validateProfile(current.body)
                            guard let verifiedUpdate, verifiedUpdate.profile != nil else {
                                throw CoreError.RealmRetired(message: realmName)
                            }
                            try self.saveRealmTrust(verifiedUpdate.stateJson, .profile, name: realmName)
                        }
                    )
                } else {
                    guard !admission.isOpen else {
                        throw RealmServiceError(message: "This Realm is open for membership, which is not supported here yet. Paste an invite link instead.")
                    }
                    guard try await RealmJoinService.hasConfirmedMembership(admission, preferences: .standard) else {
                        throw RealmServiceError(message: "This Realm requires an invitation. Paste the full invite link or an ri_ invite code.")
                    }
                }
                try checkCurrent()
                guard try profileIsCurrent() else { return }
                markRedeemed(realmName)

                guard let accepted = verifiedUpdate, let profile = accepted.profile,
                      tabs.contains(where: { $0.id == replacingTabId }) else { return }
                let profileData = admission.body
                // The signed Profile names this Realm instance; the Front manifest
                // names the application package and must not replace the instance title.
                let instanceTitle = profile.displayName.isEmpty ? title : profile.displayName
                logger.notice("📄 [discoverAuthority] Realm Profile accepted: \(profile.displayName) (\(profile.realmName)), sequence=\(profile.sequence)")

                // ④ Front acquisition: digest check → verify → extract → import.
                let publisher = try await realmPublisher(for: profile.packageType)
                try Task.checkCancellation()
                guard try profileIsCurrent() else { return }
                let publisherKeys = publisher.fixedArchiveVerificationKeys

                let digest = profile.packageSha256.lowercased()
                guard ActrPackageCache.isValidDigest(digest) else {
                    throw CoreError.AppProfileInvalid(message: "The Front package digest is invalid.")
                }
                let cachedArchiveURL = ActrPackageCache.archiveURL(forDigest: digest)
                let verified: VerifiedRealmFront
                if let cached = try? Self.verifyRealmFront(at: cachedArchiveURL, profile: profile, publisherKeys: publisherKeys) {
                    verified = cached
                } else {
                    guard let packageURL = URL(string: profile.packageHref),
                          packageURL.scheme?.lowercased() == "https" else {
                        throw RealmServiceError(message: "The package location is invalid.")
                    }
                    let downloadedURL = try await ActrPackageDownloadService.download(from: packageURL)
                    defer { try? FileManager.default.removeItem(at: downloadedURL) }
                    let actualDigest = try await ActrPackageDownloadService.sha256Digest(of: downloadedURL)
                    guard actualDigest == digest else {
                        throw RealmServiceError(message: "The downloaded package does not match the digest in the Realm Profile (PACKAGE_DIGEST_MISMATCH): expected \(digest.prefix(12))…, got \(actualDigest.prefix(12))…")
                    }
                    verified = try Self.verifyRealmFront(at: downloadedURL, profile: profile, publisherKeys: publisherKeys)
                    _ = try ActrPackageCache.installArchive(at: downloadedURL, digest: digest, replacingRejectedArchive: true)
                    ActrPackageCache.rememberDownloadURL(packageURL, digest: digest)
                }
                logger.notice("🔐 [discoverAuthority] Verified Realm Front \(profile.packageType) for Service \(profile.serviceType)")

                // Verify the manifest signature with the publisher keys the
                // profile funnel authenticated before anything is extracted.
                let frontDirectory = try ActrPackageCache.extractArchiveIfNeeded(cachedArchiveURL, digest: digest) {
                    _ = try ActrPackageManifestReader.read(
                        fromRoot: $0, requireSignature: true, additionalTrustedKeys: publisherKeys
                    )
                }
                let manifest = try ActrPackageManifestReader.read(
                    fromRoot: frontDirectory, requireSignature: true, additionalTrustedKeys: publisherKeys
                )
                candidateBinding = try Self.serviceBindingForDeclaredCapabilities(
                    manifest.capabilityManifestJSON
                ) { capabilities in
                    // Only Fronts that declare Service capabilities need Attach
                    // compatibility metadata. A verified renderer-only Front
                    // must remain loadable without a Service binding.
                    let sessionMetadata = try ActrBindings.actriumSessionMetadataForFront(
                        frontArchive: verified.bytes,
                        trustedFrontKey: verified.trustedKey,
                        serviceType: verified.serviceType,
                        servicePackageDigestHex: profile.serviceSha256
                    )
                    return try RealmServiceBinding(
                        profile: profile,
                        verifiedProfileBody: profileData,
                        front: verified.bytes,
                        metadata: sessionMetadata,
                        trustedFrontKey: verified.trustedKey,
                        capabilitiesJSON: capabilities,
                        permissions: manifest.permissions
                    )
                }
                guard try profileIsCurrent() else { return }

                try await importACTRPackageAsync(
                    from: frontDirectory,
                    replacingTabId: replacingTabId,
                    realmAddress: address,
                    recordsHistory: recordsHistory,
                    checkCurrent: checkCurrent,
                    requireSignature: true,
                    additionalTrustedKeys: publisherKeys
                )
                try checkCurrent()
                if let binding = candidateBinding {
                    RealmServiceBindings.shared.attach(binding, to: replacingTabId)
                    candidateBinding = nil
                } else {
                    RealmServiceBindings.shared.remove(replacingTabId)
                }
                if let index = tabs.firstIndex(where: { $0.id == replacingTabId }) {
                    tabs[index].title = instanceTitle
                    if recordsHistory {
                        recordVisitedURL(address, for: replacingTabId)
                    }
                    if let historyIndex {
                        tabNavigationIndex[replacingTabId] = historyIndex
                    }
                }
                saveTabs()
                logger.notice("Realm \(realmName): activated Front \(profile.packageType), Profile sequence \(profile.sequence), digest \(digest)")
            } catch is CancellationError {
                logger.debug("Realm \(realmName): navigation superseded or cancelled")
            } catch {
                guard !Task.isCancelled else { return }
                logger.warning("Realm \(realmName): navigation failed: \(error)")
                presentRealmLinkError(error)
            }
        }
        realmNavigations[replacingTabId] = (navigationId, task)
    }

    /// Serializes invite redemption across tabs, mirroring the macOS
    /// `redeemQueuedInvite`: redemptions share this installation's Realm
    /// client keys, so they run one at a time in submission order.
    private func redeemQueuedInvite(
        _ admission: RealmJoinService.VerifiedProfile, invite: RealmJoinService.Invite, load: UUID,
        checkCurrent: @escaping @MainActor () throws -> Void,
        validateProfile: @escaping @MainActor (RealmJoinService.VerifiedProfile) throws -> Void
    ) async throws -> RealmJoinService.VerifiedProfile {
        defer { PendingRealmInvites.shared.finish(load) }
        let previous = inviteRedemptionTail
        let task = Task { @MainActor in
            _ = await previous?.result
            let admitted = try await RealmJoinService.joinWithInvite(
                admission, invite: invite, label: UIDevice.current.name,
                preferences: .standard, exchange: nil,
                checkMembership: { try await RealmJoinService.hasConfirmedMembership($0, preferences: .standard) },
                checkCurrent: checkCurrent, validateProfile: validateProfile,
                beforeExchange: { PendingRealmInvites.shared.exchangeStarted(load) }
            )
            markRedeemed(admitted.profile.info.realmName)
            if let result = admitted.result {
                logger.notice("🎟️ [InviteRedeem] joined \(result.realmName): member=\(result.memberId), role=\(result.role), key=\(result.keyId)")
            }
            return admitted.profile
        }
        inviteRedemptionTail = task
        inviteRedemptionId = load
        defer {
            if inviteRedemptionId == load {
                inviteRedemptionTail = nil
                inviteRedemptionId = nil
            }
        }
        return try await task.value
    }

    /// Realms this installation has redeemed an invite for. Bookkeeping only —
    /// admission decisions always re-check with `hasConfirmedMembership`.
    private var redeemedRealms: Set<String> {
        get { Set(UserDefaults.standard.stringArray(forKey: "actr.redeemedRealms") ?? []) }
        set { UserDefaults.standard.set(Array(newValue), forKey: "actr.redeemedRealms") }
    }

    private func markRedeemed(_ realmName: String) {
        var updated = redeemedRealms
        if updated.insert(realmName).inserted { redeemedRealms = updated }
    }

    /// The Publisher Profile authenticates the keys that sign Front archives.
    private func realmPublisher(for actorType: String) async throws -> PublisherProfileInfo {
        guard let domain = actorType.split(separator: "/").first.map(String.init),
              let url = URL(string: "https://\(domain)/.well-known/actr") else {
            throw RealmServiceError(message: "The package type does not name a Publisher domain.")
        }
        let data = try await Self.fetchBoundedDocument(
            from: url,
            insecureMessage: "The publisher information was served over an insecure connection."
        )
        guard let body = String(data: data, encoding: .utf8) else {
            throw RealmServiceError(message: "The Publisher information is not valid text.")
        }
        return try RealmProfileStore.acceptPublisher(
            body: body, domain: domain, preferences: .standard
        )
    }

    private struct VerifiedRealmFront {
        let bytes: Data
        let trustedKey: Data
        let serviceType: ActrBindings.ActrType
    }

    /// Apply the same signed digest, publisher and Service checks to cached and downloaded Fronts.
    private static func verifyRealmFront(at url: URL, profile: AppProfileInfo, publisherKeys: [Data]) throws -> VerifiedRealmFront {
        guard try url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
            throw CoreError.AppProfileInvalid(message: "The Front archive is unavailable.")
        }
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        let limit = ActrPackageDownloadLimits.maxBytes
        let bytes = try handle.read(upToCount: Int(limit) + 1) ?? Data()
        guard bytes.count <= Int(limit) else { throw ActrPackageDownloadError.sizeExceeded(maxBytes: limit) }
        var matchedKey: Data?
        var lastError: Error?
        for candidate in publisherKeys {
            do {
                _ = try ActriumCore.verifyRealmFrontPackage(archive: bytes, trustedPublicKey: candidate, profile: profile)
                matchedKey = candidate
                break
            } catch {
                lastError = error
                logger.warning("🔐 [verifyRealmFront] publisher key \(candidate.prefix(4).map { String(format: "%02x", $0) }.joined())… rejected the Front: \(error)")
            }
        }
        guard let key = matchedKey else {
            logger.warning("🔐 [verifyRealmFront] all \(publisherKeys.count) publisher key(s) rejected the Front (bytes=\(bytes.count)); last error: \(String(describing: lastError))")
            throw RealmServiceError(message: "The Front package could not be verified.")
        }
        let serviceType = try ActrBindings.verifyRealmFront(
            frontArchive: bytes, trustedPublicKey: key, frontType: profile.packageType, serviceType: profile.serviceType
        )
        return VerifiedRealmFront(bytes: bytes, trustedKey: key, serviceType: serviceType)
    }

    /// Builds a Service binding only when the signed capability manifest
    /// declares Service routes or events; renderer-only Fronts stay binding-free.
    private struct DeclaredServiceCapabilities: Decodable {
        struct Service: Decodable {
            let rpc: [String]?
            let events: [String]?
        }
        let hostModules: [String: Service]
    }

    private static func serviceBindingForDeclaredCapabilities<ServiceBinding>(
        _ capabilitiesJSON: String?,
        make: (String) throws -> ServiceBinding
    ) throws -> ServiceBinding? {
        guard let capabilitiesJSON else { return nil }
        let capabilities = try JSONDecoder().decode(
            DeclaredServiceCapabilities.self,
            from: Data(capabilitiesJSON.utf8)
        )
        let service = capabilities.hostModules["service"] ?? capabilities.hostModules["host:service"]
        let hasRoutes = service?.rpc?.isEmpty == false
        let hasEvents = service?.events?.isEmpty == false
        guard hasRoutes || hasEvents else { return nil }
        return try make(capabilitiesJSON)
    }

    private func readRealmTrust(_ kind: RealmFrontTrustStore.Kind, name: String) throws -> String? {
        try RealmFrontTrustStore.read(kind, name: name)
    }

    private func saveRealmTrust(_ value: String, _ kind: RealmFrontTrustStore.Kind, name: String) throws {
        try RealmFrontTrustStore.save(value, kind, name: name)
    }

    /// Small bounded fetch for discovery documents (authority descriptor,
    /// Realm Profile, Publisher Profile): 2xx + HTTPS, and a size cap so a
    /// hostile endpoint cannot exhaust memory.
    private static func fetchBoundedDocument(
        from url: URL,
        insecureMessage: String
    ) async throws -> Data {
        var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 30)
        request.setValue("no-cache", forHTTPHeaderField: "Cache-Control")
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse,
              (200 ..< 300).contains(http.statusCode) else {
            let status = (response as? HTTPURLResponse)?.statusCode ?? -1
            throw RealmServiceError(message: "The request failed (HTTP \(status)).")
        }
        guard response.url?.scheme?.lowercased() == "https" else {
            throw RealmServiceError(message: insecureMessage)
        }
        let maxBytes = 4 * 1024 * 1024
        guard data.count <= maxBytes else {
            throw RealmServiceError(message: "The discovery document exceeds the size limit.")
        }
        return data
    }

    /// Surface a rejected actr:// link with variant-specific copy.
    private func presentRealmLinkError(_ error: Error) {
        let message: String
        switch error {
        case CoreError.AuthorityDescriptorInvalid:
            message = "The authority information for this domain is invalid."
        case CoreError.AppProfileInvalid:
            message = "The Realm Profile for this instance is invalid."
        case CoreError.RealmRetired:
            message = "This Realm instance has been retired."
        case CoreError.UriSchemeInvalid:
            message = "Only actr:// links are supported here."
        case CoreError.UriDomainInvalid:
            message = "The domain in this link is not a valid Realm domain."
        case CoreError.UriLabelInvalid:
            message = "The RealmId or ActorId in this link is missing or invalid."
        case CoreError.UriLegacyForm:
            message = "This link uses an outdated address format that is no longer supported."
        case CoreError.UriLocalRealmForeign:
            message = "This local Realm belongs to a different installation."
        case let error as RealmServiceError:
            message = error.localizedDescription
        default:
            message = "\(error)"
        }
        realmLinkError = RealmLinkError(message: message)
    }
}
