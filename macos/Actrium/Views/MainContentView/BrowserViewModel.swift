import Foundation
import AppKit // Import AppKit for NSImage
import Combine
import CryptoKit
import UniformTypeIdentifiers
import ActrBindings
import ActriumCore  // AppleActrPackageSignatureError (15-B B8 error pages)
import WebKit     // hasOnlySecureContent for the tab security badge

private let logger = AppLogger.viewModel

/// Actrium display mode - stored in ViewModel to survive view recreation
enum ActriumMode: Equatable {
    case overview
    case focus(tabId: UUID)

    var isInFocusMode: Bool {
        if case .focus = self { return true }
        return false
    }
}

/// Protocol for objects that publish actriumMode changes
/// Used by ViewBridgeCoordinatorManager to subscribe to mode changes
protocol ActriumModePublisher: AnyObject {
    var actriumMode: ActriumMode { get }
    var actriumModePublisher: AnyPublisher<ActriumMode, Never> { get }
    /// Ids of the tabs this window currently owns; used to scope renderer
    /// mode updates to the tabs of the window that changed mode.
    var tabIdsPublisher: AnyPublisher<[UUID], Never> { get }
}

@MainActor
class BrowserViewModel: ObservableObject, ActriumModePublisher {
    // MARK: - ActriumModePublisher conformance
    var actriumModePublisher: AnyPublisher<ActriumMode, Never> {
        $actriumMode.eraseToAnyPublisher()
    }
    var tabIdsPublisher: AnyPublisher<[UUID], Never> {
        $tabs.map { $0.map(\.id) }.eraseToAnyPublisher()
    }
    @Published var tabs: [Tab] = [] {
        didSet { tabsRevision &+= 1 }
    }
    @Published var currentTabId: UUID? {
        didSet {
            guard currentTabId != oldValue else { return }
            if let oldValue, deferredRealmLinks[oldValue] != nil {
                cancelRealmRefresh(oldValue)
                pendingInviteRedeems.removeValue(forKey: oldValue)
            }
            openSelectedDeferredRealm()
        }
    }
    // Default that all tabs are left-side panel visible; overrides are recorded only when user switching
    @Published private var leftPanelVisibility: [UUID: Bool] = [:]

    // MARK: - Tab Groups
    @Published var tabGroups: [TabGroup] = [] {
        didSet { tabsRevision &+= 1 }
    }

    /// Bumped whenever `tabs` or `tabGroups` change, so the derived group
    /// organization can be memoized instead of rebuilt for every Tab (which
    /// made the tab strip O(n²) once dozens of tabs were open).
    private var tabsRevision = 0
    private var organizedGroupsCache: (revision: Int, value: [TabGroupWithTabs])?

    // 🔴 Development debugging: Go straight into the action Focus Mode
    @Published var shouldStartInFocusMode: Bool = true

    /// Actrium display mode (Overview vs Focus)
    /// Stored here to survive view recreation when DevTools layout changes
    @Published var actriumMode: ActriumMode = .overview {
        didSet {
            guard oldValue != actriumMode else { return }
            if case .focus(let id) = actriumMode { RealmServiceBindings.shared.discoveryReentered(id) }
            if case .focus(let previous) = oldValue,
               let index = tabs.firstIndex(where: { $0.id == previous }) {
                tabs[index].lastForegroundUse = Date()
            }
        }
    }

    enum AddressBarFocusPresentation: Equatable {
        case immediate
        case afterTabStripSettles
    }

    @Published private(set) var addressBarFocusPresentation: AddressBarFocusPresentation = .immediate

    /// Flag to trigger address bar focus (set by addNewTab, consumed by view).
    @Published var shouldAutoFocusAddressBar: Bool = false {
        didSet {
            if !shouldAutoFocusAddressBar { addressBarFocusPresentation = .immediate }
        }
    }

    /// Current tab loading state (for web content)
    @Published var isCurrentTabLoading: Bool = false

    /// Current tab loading progress (0.0 to 1.0)
    @Published var loadingProgress: Double = 0

    @Published var bookmarkToEdit: Bookmark?

    // MARK: - Package Direct-Link Download (15-B B1)
    // Confirm-before-connect flow: confirm → download (size cap) → SHA-256 → import.

    /// Package link awaiting user confirmation (confirm sheet is presented).
    @Published var pendingPackageDownload: PendingPackageDownload?

    /// In-flight package download (progress sheet is presented).
    @Published var activePackageDownload: ActivePackageDownload?

    @Published private var pendingInviteRedeems: [UUID: PendingInviteRedeem] = [:]

    var pendingInviteRedeem: PendingInviteRedeem? {
        currentTabId.flatMap { pendingRealmInvite(for: $0) }
    }

    func pendingRealmInvite(for tabId: UUID) -> PendingInviteRedeem? {
        guard let pending = pendingInviteRedeems[tabId],
              tabs.contains(where: { pending.matches($0) }) else { return nil }
        return pending
    }

    @Published private var inviteRedemptionId: UUID?
    var inviteRedemptionInFlight: Bool { inviteRedemptionId != nil }
    private var inviteRedemptionTail: Task<RealmJoinService.VerifiedProfile, Error>?
    private let pendingRealmInvites: PendingRealmInvites
    private let realmPreferences: UserDefaults
    private let realmTrustDirectory: URL?
    private var realmTrustObserver: AnyCancellable?
    private var tabTitleObserver: AnyCancellable?

    /// Realm names remembered for session restore. Admission checks the current device separately.
    private var redeemedRealms: Set<String> {
        get { Set(realmPreferences.stringArray(forKey: "actr.redeemedRealms") ?? []) }
        set { realmPreferences.set(Array(newValue), forKey: "actr.redeemedRealms") }
    }

    private func markRedeemed(_ realmName: String) {
        var updated = redeemedRealms
        if updated.insert(realmName).inserted { redeemedRealms = updated }
    }

    /// Current download task handle, kept for cancellation.
    private var packageDownloadTask: Task<Void, Never>?

    private struct LoadedRealmFront {
        let address: URL
        let selection: RealmFrontSelection
    }

    private struct VerifiedRealmFront {
        let bytes: Data
        let trustedKey: Data
        let serviceType: ActrBindings.ActrType
    }

    private struct LocalFrontScope: Equatable {
        let realm: String
        let provider: String
        let issuer: String
        let front: RealmPackageInfo
        let service: RealmPackageInfo
        let publicKey: Data
    }

    private struct LocalFrontApproval {
        let scope: LocalFrontScope
        let file: LocalRealmFrontFile
    }

    private var localFrontApprovals: [UUID: LocalFrontApproval] = [:]
    private var deferredRealmLinks: [UUID: ActrUriInfo] = [:]

    private var loadedRealmFronts: [UUID: LoadedRealmFront] = [:]
    private struct LocalInstanceRecovery {
        let address: URL
        var recordVisit: Bool
    }

    private var realmRefreshes: [UUID: (
        id: UUID, task: Task<Void, Never>, inviteCode: String?, localInstance: LocalInstanceRecovery?
    )] = [:]

    // MARK: - Instance Creation (15-B B6)
    // Confirm → serviceCreate → URI replace (replace, not push; history keeps only the
    // final instance address; on failure the package URL stays unchanged).

    /// Package import awaiting instance-creation confirmation (confirm sheet).
    @Published private var pendingInstanceCreations: [UUID: PendingInstanceCreation] = [:]

    var pendingInstanceCreation: PendingInstanceCreation? {
        guard actriumMode.isInFocusMode else { return nil }
        return currentTabId.flatMap { pendingInstanceCreations[$0] }
    }

    /// Prototype instance store (15 §5: the mock ActrId skeleton keeps the
    /// interface identical to the real ID; switch to the real actr-ffi
    /// backend once delivered — shell call sites unchanged).
    private let serviceInstanceStore: ActrServiceInstanceProviding

    // MARK: - Grid Slot Position Management

    /// Tab ID → grid slot index mapping
    @Published var tabSlotPositions: [UUID: Int] = [:]

    /// Toolbar Actual height (from view measurements)
    @Published var toolbarHeight: CGFloat = 52 // Default value, updated in view

    /// History view model reference for recording ACTR app visits
    weak var historyVM: HistoryViewModel?
    private let historyVisitRecorder: ((Tab) -> Void)?
    private lazy var appRepository = AppRepository()
    private let saveBrowserSession: ([Tab], UUID?) -> Void
    private let chooseLocalFrontFile: (NSOpenPanel) -> URL?
    private let fetchRealmDocument: @MainActor (URL, String) async throws -> Data
    private let joinOpenRealm: @MainActor (RealmJoinService.VerifiedProfile) async throws -> Void
    private let inviteMembershipExchange: RealmJoinService.InviteExchange?
    private let confirmRealmMembership: @MainActor (RealmJoinService.VerifiedProfile) async throws -> Bool
    private let downloadArchive: @MainActor (URL) async throws -> URL
    private let guestStorageDatabase: GuestStorageDatabase

    var currentTab: Tab? {
        guard let currentTabId = currentTabId else { return nil }
        return tabs.first(where: { $0.id == currentTabId })
    }

    init(
        chooseLocalFrontFile: @escaping (NSOpenPanel) -> URL? = { panel in
            panel.runModal() == .OK ? panel.url : nil
        },
        realmPreferences: UserDefaults = .standard,
        realmTrustDirectory: URL? = nil,
        appRepository: AppRepository? = nil,
        guestStorageDatabase: GuestStorageDatabase = .shared,
        pendingRealmInvites: PendingRealmInvites? = nil,
        fetchRealmDocument: (@MainActor (URL, String) async throws -> Data)? = nil,
        joinOpenRealm: (@MainActor (RealmJoinService.VerifiedProfile) async throws -> Void)? = nil,
        inviteMembershipExchange: RealmJoinService.InviteExchange? = nil,
        confirmRealmMembership: (@MainActor (RealmJoinService.VerifiedProfile) async throws -> Bool)? = nil,
        downloadArchive: (@MainActor (URL) async throws -> URL)? = nil,
        serviceInstanceStore: ActrServiceInstanceProviding? = nil,
        historyVisitRecorder: ((Tab) -> Void)? = nil,
        saveBrowserSession: @escaping ([Tab], UUID?) -> Void = { tabs, currentTabId in
            BrowserDataRepository.shared.saveSession(tabs: tabs, currentTabId: currentTabId)
        }
    ) {
        self.chooseLocalFrontFile = chooseLocalFrontFile
        self.historyVisitRecorder = historyVisitRecorder
        self.realmPreferences = realmPreferences
        self.realmTrustDirectory = realmTrustDirectory
        self.guestStorageDatabase = guestStorageDatabase
        self.pendingRealmInvites = pendingRealmInvites ?? .shared
        self.fetchRealmDocument = fetchRealmDocument ?? Self.fetchBoundedDocument(from:insecureMessage:)
        self.joinOpenRealm = joinOpenRealm ?? {
            try await RealmJoinService.joinOpen($0, label: "Mac", preferences: realmPreferences)
        }
        self.inviteMembershipExchange = inviteMembershipExchange
        self.confirmRealmMembership = confirmRealmMembership ?? {
            try await RealmJoinService.hasConfirmedMembership($0, preferences: realmPreferences)
        }
        self.downloadArchive = downloadArchive ?? { try await ActrPackageDownloadService.download(from: $0) }
        self.serviceInstanceStore = serviceInstanceStore ?? MockActrServiceInstanceStore.shared
        self.saveBrowserSession = saveBrowserSession
        if let appRepository { self.appRepository = appRepository }
        // Initialize slot positions first
        initializeSlotPositions()

        // Create initial StartUp tab
        let startTab = Tab(
            title: "Start Page",
            systemTabType: .startPage,
            backgroundColor: AppColors.nativeTabBackgroundHex
        )
        tabs.append(startTab)
        currentTabId = startTab.id
        tabSlotPositions[startTab.id] = 0
        actriumMode = .focus(tabId: startTab.id)

        realmTrustObserver = NotificationCenter.default
            .publisher(for: AppProfileStore.didRetire, object: realmPreferences)
            .merge(with: NotificationCenter.default.publisher(
                for: AppProfileStore.didUpdateAuthorityKeys, object: realmPreferences
            ))
            .sink { [weak self] notice in
                if let realm = notice.userInfo?["realm"] as? String {
                    self?.stopRetiredRealm(realm)
                } else if let domain = notice.userInfo?["domain"] as? String,
                          let keyIds = notice.userInfo?["signingKeyIds"] as? [String] {
                    self?.stopRevokedRealmRuntimes(domain: domain, trustedKeys: Set(keyIds))
                }
            }

        tabTitleObserver = NotificationCenter.default
            .publisher(for: .tabTitleChanged)
            .sink { [weak self] notice in
                guard let self,
                      let tabId = notice.userInfo?["tabId"] as? UUID,
                      let title = notice.userInfo?["title"] as? String,
                      let tab = self.tabs.first(where: { $0.id == tabId }) else { return }
                // Multi-process titles carry their originating reloadKey. A
                // queued title from before a same-worker reload must not
                // overwrite the replacement content. Legacy IPC has no key.
                if let reloadKey = notice.userInfo?["reloadKey"] as? Int,
                   reloadKey != tab.reloadNonce { return }
                self.updateTabTitle(for: tabId, title: title)
            }
    }

    // Tab runtime cleanup is explicit on the main actor.
    nonisolated deinit {}

    /// Whether this window owns the shared restart snapshot (15-B B7).
    /// Exactly one window owns it at a time: the launch-restore window at
    /// first, then a surviving window takes over when the owner closes.
    /// Non-owner windows (⌘N, dock reopen, group transfer) must never write
    /// the snapshot — their tab mutations would overwrite the owner's
    /// session (a fresh window holding only a Start Page would erase it).
    var ownsSessionPersistence = true

    /// Invoked when the last tab in this window is closed so the owning
    /// window controller closes only this window (instead of terminating the
    /// whole application and closing every other window).
    var onRequestWindowClose: (() -> Void)?

    private func persistBrowserPageSession() {
        guard ownsSessionPersistence, !restoringSession else { return }
        saveBrowserSession(tabs, currentTabId)
    }

    /// Take over restart-snapshot ownership after the owner window closed,
    /// persisting this window's tabs so the snapshot reflects a live window.
    func adoptSessionPersistence() {
        guard !ownsSessionPersistence else { return }
        ownsSessionPersistence = true
        persistBrowserPageSession()
    }

    func requestAddressBarFocus(
        presentation: AddressBarFocusPresentation = .immediate
    ) {
        addressBarFocusPresentation = presentation
        shouldAutoFocusAddressBar = true
    }

    @discardableResult
    func addNewTab(focusAddressBar: Bool = true, select: Bool = true) -> Tab {
        logger.debug("🆕 Start New Tab...")
        let newTab = Tab(
            title: "New Tab",
            systemTabType: .startPage,
            backgroundColor: AppColors.nativeTabBackgroundHex
        )
        tabs.append(newTab)
        // Simplification: Add directly to the end
        tabSlotPositions[newTab.id] = tabs.count - 1

        if select {
            currentTabId = newTab.id
            actriumMode = .focus(tabId: newTab.id)
            if focusAddressBar {
                requestAddressBarFocus(presentation: .afterTabStripSettles)
            } else {
                shouldAutoFocusAddressBar = false
            }
        }

        logger.notice(" New Tab Created: \(newTab.title), Location: \(self.tabs.count - 1)")
        // A native Start Page has no restorable HTTP(S) URL. Persist after
        // navigation instead of rewriting SQLite on the ⌘T path.
        return newTab
    }

    func canOpenDiscovery(for tab: Tab) -> Bool {
        tab.showsGuest && RealmServiceBindings.shared.binding(for: tab.id) != nil
    }

    func openDiscovery(for source: UUID) {
        guard let tab = currentTab, tab.id == source, canOpenDiscovery(for: tab) else { return }
        addNewTab(focusAddressBar: false)
        navigateCurrentTab(to: "\(SystemTabType.actrDiscovery.aboutURL.absoluteString)/\(source.uuidString)")
    }

    /// Open or switch to a system tab (History, Bookmarks)
    /// Returns the existing tab if already open, otherwise creates a new one
    @discardableResult
    func openSystemTab(_ type: SystemTabType) -> Tab {
        defer { persistBrowserPageSession() }
        shouldAutoFocusAddressBar = false
        // Check if a system tab of this type is already open
        if let existingTab = tabs.first(where: { $0.systemTabType == type }) {
            // Switch to existing tab
            currentTabId = existingTab.id
            actriumMode = .focus(tabId: existingTab.id)
            logger.debug("🔄 Switch to an existing system label: \(type.title)")
            return existingTab
        }

        // Create new system tab with about: URL
        let newTab = Tab(
            title: type.title,
            url: type.aboutURL,
            systemTabType: type,
            backgroundColor: AppColors.nativeTabBackgroundHex
        )
        tabs.append(newTab)
        currentTabId = newTab.id
        tabSlotPositions[newTab.id] = tabs.count - 1
        actriumMode = .focus(tabId: newTab.id)

        logger.notice("📱 Created System Label: \(type.title) (\(type.aboutURL.absoluteString)), Location: \(self.tabs.count - 1)")
        return newTab
    }

    func switchToTab(id: UUID) {
        if let tab = tabs.first(where: { $0.id == id }) {
            logger.debug("🔄 Switch to Tab: \(tab.title)")
        }
        currentTabId = id
        // Ensure actrium is in focus mode when switching tabs
        actriumMode = .focus(tabId: id)
        // The badge reflects the tab being brought forward, not the one left.
        refreshTabSecurityState(for: id)
        persistBrowserPageSession()
    }

    func resolveCapabilityPermission(
        tabId: UUID,
        capability: String,
        choice: CapabilityPermissionChoice
    ) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else {
            return
        }
        let tab = tabs[index]
        let stored = CapabilityPermissionStore.shared.decide(
            tabId: tabId,
            appId: tab.appId,
            version: nil,
            capability: capability,
            choice: choice
        )
        guard stored else { return }
        tabs[index].capabilityRevision += 1
        objectWillChange.send()
        persistBrowserPageSession()
    }

    func releaseRuntimeForWindowClose() {
        invalidateRealmNavigationForWindowClose()
        for tab in tabs { releaseTabRuntime(tab.id) }
    }

    private func releaseTabRuntime(_ id: UUID, preserveRealmLoad: Bool = false) {
        cancelPackageDownload(for: id)
        pendingInstanceCreations.removeValue(forKey: id)
        localFrontApprovals.removeValue(forKey: id)
        if !preserveRealmLoad {
            cancelRealmRefresh(id)
            pendingInviteRedeems.removeValue(forKey: id)
            deferredRealmLinks.removeValue(forKey: id)
        }
        loadedRealmFronts.removeValue(forKey: id)
        TabSnapshotCacheManager.shared.invalidate(tabId: id)
        WebViewHolderManager.shared.remove(tabId: id)
        ViewBridgeHostViewManager.shared.remove(tabId: id)
        RealmServiceBindings.shared.remove(id)
        RendererLifecycleManager.shared.tabDidClose(id)
        CapabilityPermissionStore.shared.clearSessionGrants(tabId: id)
    }

    private func detachRealmFront(from tabId: UUID) {
        loadedRealmFronts.removeValue(forKey: tabId)
        RealmServiceBindings.shared.remove(tabId)
    }

    func closeTab(id: UUID) {
        releaseTabRuntime(id)
        // Get the slot position of the tab being closed
        guard let closedPosition = tabSlotPositions[id] else {
            logger.warning(" Cannot find tab slot position")
            return
        }

        // If this is the last tab, close only this window instead of
        // terminating the entire application (other open windows must stay alive).
        if tabs.count == 1 {
            logger.debug("🚪 Closing last tab in window")
            if ownsSessionPersistence {
                saveBrowserSession([], nil)
            }
            onRequestWindowClose?()
            return
        }

        // Switch to the adjacent label if the current tab is closed
        if currentTabId == id {
            let wasInFocusMode = actriumMode.isInFocusMode
            if let index = tabs.firstIndex(where: { $0.id == id }) {
                var newTabId: UUID?
                if index > 0 {
                    newTabId = tabs[index - 1].id
                } else if index < tabs.count - 1 {
                    newTabId = tabs[index + 1].id
                }
                if let newTabId {
                    currentTabId = newTabId
                    // Preserve Focus mode when closing current tab
                    if wasInFocusMode {
                        actriumMode = .focus(tabId: newTabId)
                    }
                }
            }
        }

        // Remove Tab
        tabs.removeAll(where: { $0.id == id })

        // Remove the location map of this tab
        tabSlotPositions.removeValue(forKey: id)

        // Reorganization position: reduce all positions larger than the deleted position1
        for tabId in tabs.map({ $0.id }) {
            if let position = tabSlotPositions[tabId], position > closedPosition {
                tabSlotPositions[tabId] = position - 1
            }
        }

        logger.debug("🗑️ Close Tab, Location \(closedPosition)Remaining \(self.tabs.count) Tab")
        persistBrowserPageSession()
    }

    func reorderTab(fromIndex source: Int, toIndex destination: Int) {
        guard source >= 0, source < tabs.count,
              destination >= 0, destination <= tabs.count,
              source != destination else { return }

        let movedTab = tabs.remove(at: source)
        let insertIndex = destination > source ? destination - 1 : destination
        tabs.insert(movedTab, at: insertIndex)

        logger.debug("🔄 Tab Reorder: From Index \(source) Move To \(insertIndex)")
        persistBrowserPageSession()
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
        persistBrowserPageSession()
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
        persistBrowserPageSession()
    }

    /// Keep pointer-driven toolbar moves in memory until mouse-up. Persisting
    /// every crossed slot would stall the drag and could remove a group while
    /// its last tab is passing through another section.
    func moveTabInteractively(tabId: UUID, toIndex: Int, groupId: UUID?) {
        guard let fromIndex = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        tabs[fromIndex].groupId = groupId
        let tab = tabs.remove(at: fromIndex)
        tabs.insert(tab, at: min(max(0, toIndex), tabs.count))
    }

    func moveGroupInteractively(groupId: UUID, toIndex: Int) {
        let movingTabs = tabs.filter { $0.groupId == groupId }
        guard !movingTabs.isEmpty else { return }
        tabs.removeAll { $0.groupId == groupId }
        tabs.insert(contentsOf: movingTabs, at: min(max(0, toIndex), tabs.count))
    }

    func commitInteractiveTabReorder() {
        let populatedGroupIDs = Set(tabs.compactMap(\.groupId))
        tabGroups.removeAll { !populatedGroupIDs.contains($0.id) }
        tabSlotPositions = Dictionary(
            uniqueKeysWithValues: tabs.enumerated().map { ($0.element.id, $0.offset) }
        )
        persistBrowserPageSession()
    }

    /// Insert a tab received from another window (cross-window drag)
    func insertTabFromCrossWindow(
        _ tab: Tab, at index: Int, groupId: UUID?, select: Bool = true, recordLocalInstanceVisit: Bool = false
    ) {
        var newTab = tab
        newTab.groupId = groupId
        let wasRetrying = newTab.actrOpenRetryId != nil
        // The destination starts its own request for a transferred Realm retry.
        newTab.actrOpenRetryId = nil
        var localRecoveryAddress: URL?
        if newTab.actrOpenFailure == nil || wasRetrying,
           let address = newTab.url, address.scheme?.lowercased() == "actr" {
            let linkAddress = ActrLinkInvite.strippingInviteArgs(from: address.absoluteString)
            newTab.url = linkAddress.flatMap { URL(string: $0) }
            let link = newTab.url.flatMap {
                try? ActriumCore.parseActrUri(
                    uri: $0.absoluteString, installationId: InstallationIdProvider.getOrCreate()
                )
            }
            if link?.isLocal == true {
                if wasRetrying || newTab.contentType == .empty {
                    localRecoveryAddress = newTab.url
                }
            } else {
                // Reopen remote Realm addresses through signed discovery in the destination.
                if !wasRetrying { Self.clearRealmContent(&newTab) }
                deferredRealmLinks[newTab.id] = link
            }
        }

        let targetIndex = min(max(0, index), tabs.count)
        tabs.insert(newTab, at: targetIndex)
        tabSlotPositions[newTab.id] = tabs.count - 1
        if select {
            currentTabId = newTab.id
            if actriumMode.isInFocusMode { actriumMode = .focus(tabId: newTab.id) }
        }

        logger.notice(" Insert across Window Tab: \(newTab.title) To Location \(targetIndex), Group: \(groupId?.uuidString ?? "None")")
        if let localRecoveryAddress {
            restoreInstanceTab(
                address: localRecoveryAddress, title: newTab.title, tabIndex: targetIndex,
                recordRealmVisit: recordLocalInstanceVisit
            )
        } else {
            persistBrowserPageSession()
        }
    }

    private func openSelectedDeferredRealm() {
        guard let id = currentTabId, let link = deferredRealmLinks[id],
              realmRefreshes[id] == nil, pendingInviteRedeem == nil,
              let index = tabs.firstIndex(where: { $0.id == id }),
              let address = tabs[index].url else { return }
        handleResolvedRealmLink(link, input: address.absoluteString, tabIndex: index, recordRealmVisit: false)
    }

    /// Remove a tab by ID (used for cross-window drag source cleanup)
    func removeTabById(_ tabId: UUID) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        releaseTabRuntime(tabId)
        let tab = tabs[index]
        let oldGroupId = tab.groupId

        tabs.remove(at: index)
        if let removedPosition = tabSlotPositions.removeValue(forKey: tabId) {
            for id in tabs.map(\.id) {
                if let position = tabSlotPositions[id], position > removedPosition {
                    tabSlotPositions[id] = position - 1
                }
            }
        }

        // Update current tab if needed
        if currentTabId == tabId {
            currentTabId = tabs.isEmpty ? nil : tabs[max(0, index - 1)].id
        }
        if case .focus(let focusedId) = actriumMode, focusedId == tabId {
            actriumMode = currentTabId.map { .focus(tabId: $0) } ?? .overview
        }

        // Clean up empty group
        if let oldId = oldGroupId {
            cleanupEmptyGroup(oldId)
        }

        logger.debug("🗑️ Remove across Window Tab: \(tab.title)")
        persistBrowserPageSession()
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

        if isDirectory.boolValue {
            // Directory mode - use directly
            rootDir = resolvedURL
        } else {
            // Package archive mode — digest-addressed cache (15-B B2, 05 §15).
            do {
                let digest = try ActrPackageDownloadService.sha256FileSync(at: resolvedURL)
                let archiveURL = try ActrPackageCache.installArchive(at: resolvedURL, digest: digest)
                rootDir = try ActrPackageCache.extractArchiveIfNeeded(archiveURL, digest: digest) {
                    try self.validateExtractedPackage(at: $0)
                }
            } catch {
                logger.error(" [restoreGroup] .actr Loading failed:\(error.localizedDescription)")
                return
            }
        }

        do {
            let manifestInfo = try readPackageManifest(fromRoot: rootDir, requireSignature: !isDirectory.boolValue)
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
                guestExtractedPath: isDirectory.boolValue ? nil : rootDir.path,
                guestEntry: !isDirectory.boolValue && unifiedScript != nil
                    ? manifestInfo.unifiedScript
                    : nil,
                capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                localStorageOrigin: manifestInfo.storageOrigin(devDirectory: isDirectory.boolValue ? resolvedURL : nil),
                contractName: manifestInfo.contractName,
                contractVersion: manifestInfo.contractVersion,
                permissions: manifestInfo.permissions,
                leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible,
                verifiedAppName: manifestInfo.name
            )
            tabs.append(newTab)
            tabSlotPositions[newTab.id] = tabs.count - 1
            leftPanelVisibility[newTab.id] = newTab.leftPanelDefaultVisible
            logger.notice(" [restoreGroup] Loaded .actr To Group: \(tabTitle)")
            persistBrowserPageSession()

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
        if let cache = organizedGroupsCache, cache.revision == tabsRevision {
            return cache.value
        }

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

        organizedGroupsCache = (revision: tabsRevision, value: result)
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

        guard let pos1 = tabSlotPositions[id1],
              let pos2 = tabSlotPositions[id2] else {
            logger.warning(" Cannot swap: slot position not found")
            return
        }

        tabSlotPositions[id1] = pos2
        tabSlotPositions[id2] = pos1
        logger.debug("🔄 Swapped slot positions: \(pos1) ↔ \(pos2)")
    }

    /// Get tabs sorted by their slot position
    func tabsSortedBySlotPosition() -> [(tab: Tab, position: Int)] {
        return tabs.compactMap { tab in
            guard let position = tabSlotPositions[tab.id] else { return nil }
            return (tab, position)
        }.sorted { $0.position < $1.position }
    }

    func updateCurrentTabTitle(_ title: String) {
        guard let currentTabId = currentTabId,
              let index = tabs.firstIndex(where: { $0.id == currentTabId }) else { return }
        tabs[index].title = title
        persistBrowserPageSession()
    }

    /// Update title for a specific tab
    func updateTabTitle(for tabId: UUID, title: String) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        tabs[index].title = title
        persistBrowserPageSession()
    }

    /// Re-read a tab's address verdict from its live web view and store it, so
    /// the security badge matches what WebKit currently reports. Called on
    /// navigation events and tab switches; never creates a web view.
    ///
    /// WebKit's mixed-content verdict describes the committed document, not
    /// the address bar. `navigateCurrentTab` writes the destination before
    /// WebKit swaps documents, the URL observer reports provisional
    /// destinations, and failed navigations leave the destination address
    /// behind — in each case reading the verdict would pair the new address
    /// with the previous document and badge an unvalidated page `.trusted`.
    /// The verdict is therefore only read when the tab's address is exactly
    /// the one the committed document reports (the holder's `committedURL`,
    /// advanced only by a finished navigation or a same-document URL change);
    /// otherwise https resolves to `.unknown` until the navigation that
    /// owns the address finishes and re-reports.
    func refreshTabSecurityState(for tabId: UUID) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        guard let holder = WebViewHolderManager.shared.existingHolder(for: tabId) else {
            let state = TabSecurityState.resolve(url: tabs[index].url, hasOnlySecureContent: nil)
            guard tabs[index].securityState != state else { return }
            tabs[index].securityState = state
            return
        }
        let state = TabSecurityState.resolve(
            url: tabs[index].url ?? holder.currentURL,
            hasOnlySecureContent: tabs[index].url == holder.committedURL
                ? holder.webView.hasOnlySecureContent
                : nil
        )
        guard tabs[index].securityState != state else { return }
        tabs[index].securityState = state
    }

    /// Update URL for a specific tab (for web navigation)
    func updateTabURL(for tabId: UUID, url: URL) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else {
            logger.warning("⚠️ [updateTabURL] Tab not found: \(tabId)")
            return
        }
        // WebKit can report a URL from the old page after the tab has been
        // explicitly switched to non-web content (Realm, package, or system
        // page); reject those late updates. A web tab that merely navigated
        // to about:blank still owns its webview (an address-bar about:blank
        // becomes the system start page instead), so it must keep accepting
        // URL updates — otherwise Back cannot restore the previous page.
        guard tabs[index].systemTabType == nil,
              tabs[index].bundleFingerprint == nil,
              let currentURL = tabs[index].url,
              currentURL.scheme == "http" || currentURL.scheme == "https"
                || currentURL.absoluteString.hasPrefix("about:blank")
        else {
            logger.debug("🔗 [updateTabURL] Ignored \(url.absoluteString) for non-web tab \(tabId)")
            return
        }
        let oldURL = tabs[index].url?.absoluteString ?? "nil"
        tabs[index].url = url
        logger.notice("🔗 [updateTabURL] Tab \(tabId) URL updated from \(oldURL) to \(url.absoluteString)")
        persistBrowserPageSession()
    }

    func webTabDidActivateLink(_ tabId: UUID) {
        // Ownership, not classification: a web tab showing about:blank
        // classifies as .empty but still owns its webview, and its pending
        // Realm load must yield to user navigation just the same.
        guard let tab = tabs.first(where: { $0.id == tabId }),
              tab.systemTabType == nil, tab.bundleFingerprint == nil else { return }
        localFrontApprovals.removeValue(forKey: tabId)
        deferredRealmLinks.removeValue(forKey: tabId)
        pendingInviteRedeems.removeValue(forKey: tabId)
        cancelRealmRefresh(tabId)
        cancelPackageDownload(for: tabId)
    }

    /// Update background color for a specific tab
    func updateTabBackgroundColor(for tabId: UUID, color: String) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        // Only update if changed
        if tabs[index].backgroundColor != color {
            logger.notice("🎨 [BrowserViewModel] Updating background color for tab \(self.tabs[index].title): \(color)")
            tabs[index].backgroundColor = color
        }
    }

    /// Navigation Current Tab To Assign URL Or apply ID
    func openURLInNewTab(_ url: URL) {
        if url.scheme?.lowercased() == "actr",
           let code = ActrLinkInvite.invite(from: url.absoluteString), hasPendingInvite(code) { return }
        if ActrInstanceAddress.isLocalInstanceURL(url),
           let index = tabs.firstIndex(where: { $0.id == currentTabId }) {
            openRealmAddress(url.absoluteString, tabIndex: index, opensInNewTab: true, recordRealmVisit: true)
            return
        }
        // The package flow creates its tab once the download has been accepted.
        let opensPackage = ActrPackageLinkPolicy.isPackageDownloadURL(url)
        if !opensPackage {
            addNewTab(focusAddressBar: false)
        }
        navigateCurrentTab(to: url.absoluteString, packageOpensInNewTab: opensPackage)
    }

    /// Unified navigation portal - Process all types of input
    /// - If the input is about: URLNavigator to the corresponding system application
    /// - If the input is actro:// URLLoad Actrium Apply
    /// - If the input is http/https URL, as Web Load
    /// - Load if input is a local file path ACTR Apply
    /// - Otherwise, as app id Process
    func navigateCurrentTab(
        to input: String, fromAddressBar: Bool = false,
        packageOpensInNewTab: Bool = false, recordRealmVisit: Bool = true
    ) {
        let trimmed = input.trimmingCharacters(in: .whitespacesAndNewlines)
        let isStandaloneInvite = trimmed.hasPrefix("ri_")
        let isRealmAddress = trimmed.lowercased().hasPrefix("actr://")
        guard !isStandaloneInvite || fromAddressBar else { return }
        let inviteCode = isStandaloneInvite ? trimmed : (isRealmAddress ? ActrLinkInvite.invite(from: trimmed) : nil)
        if let inviteCode, hasPendingInvite(inviteCode) { return }

        // Address-bar navigation must always land somewhere: create a tab
        // when the window has none (e.g. right after a relaunch).
        if currentTabId == nil || tabs.firstIndex(where: { $0.id == currentTabId }) == nil {
            addNewTab(focusAddressBar: false)
        }
        guard let currentTabId = currentTabId,
              let index = tabs.firstIndex(where: { $0.id == currentTabId }) else {
            logger.warning("⚠️ [navigateCurrentTab] No Current tab after creating one")
            return
        }

        if let pending = realmRefreshes[currentTabId]?.localInstance,
           ActrLinkInvite.strippingInviteArgs(from: trimmed) == pending.address.absoluteString {
            if recordRealmVisit { realmRefreshes[currentTabId]?.localInstance?.recordVisit = true }
            return
        }

        cancelRealmRefresh(currentTabId)
        cancelPackageDownload(for: currentTabId)
        pendingInstanceCreations.removeValue(forKey: currentTabId)
        localFrontApprovals.removeValue(forKey: currentTabId)
        deferredRealmLinks.removeValue(forKey: currentTabId)
        pendingInviteRedeems.removeValue(forKey: currentTabId)

        // A standalone invite goes through the Realm flow before address or search handling.
        if isStandaloneInvite {
            do {
                let address = try RealmJoinService.address(forInvite: trimmed)
                openRealmAddress(address, tabIndex: index, inviteText: trimmed, recordRealmVisit: recordRealmVisit)
            } catch {
                logger.warning("Actr invitation address could not be resolved: \(error)")
                showActrOpenFailure(.invalidLink, at: index, address: nil)
            }
            return
        }
        if isRealmAddress {
            openRealmAddress(trimmed, tabIndex: index, recordRealmVisit: recordRealmVisit)
            return
        }

        // 1. Check for local file path
        if isLocalFilePath(trimmed) {
            let fileURL = URL(fileURLWithPath: trimmed).standardizedFileURL
            var isDirectory: ObjCBool = false
            if FileManager.default.fileExists(atPath: fileURL.path, isDirectory: &isDirectory) {
                if isDirectory.boolValue {
                    logger.notice("📂 [navigateCurrentTab] Load Development Directory: \(fileURL.path)")
                    loadFromDevDirectory(fileURL)
                } else {
                    logger.notice("📦 [navigateCurrentTab] Load ACTR Package: \(fileURL.path)")
                    importACTRPackage(from: fileURL)
                }
                return
            } else {
                logger.warning("⚠️ [navigateCurrentTab] File does not exist: \(fileURL.path)")
                if fileURL.pathExtension.lowercased() == "actr" {
                    showActrOpenFailure(.packageNotFound, at: index, address: fileURL)
                }
                return
            }
        }

        // 2. Check for yes or no URL
        if let url = parseURL(trimmed) {
            // Check if it's an about: URL for system apps
            if let systemType = SystemTabType.from(url: url) {
                logger.notice("📱 [navigateCurrentTab] Navigation to System Application: \(url.absoluteString)")
                detachRealmFront(from: currentTabId)
                tabs[index].reloadNonce &+= 1
                // Update Tab to system app
                tabs[index].systemTabType = systemType
                tabs[index].actrOpenFailure = nil
                tabs[index].url = url
                tabs[index].title = systemType.title
                // Clear web/RN content
                tabs[index].unifiedScript = nil
                tabs[index].capabilityManifestJSON = nil
                tabs[index].localStorageOrigin = nil
                tabs[index].localStoragePublisherIdentity = nil
                tabs[index].preparedLocalStorage = nil
                tabs[index].leftPanelScript = nil
                tabs[index].rightPanelScript = nil
                tabs[index].guestScript = nil
                tabs[index].guestExtractedPath = nil
                tabs[index].guestEntry = nil
                tabs[index].htmlContent = nil
                tabs[index].contractName = nil
                tabs[index].legacyActrBridge = false
                objectWillChange.send()
                persistBrowserPageSession()
                return
            }

            // Resolve registered package IDs and absolute package paths.
            if ActriumAppURLScheme.isSupported(url.scheme) {
                var sourcePath: String?

                if let bundleId = ActriumAppURLScheme.bundleId(from: url) {
                    logger.notice("📱 [navigateCurrentTab] Navigator to Actrium Apply (bundleId): \(bundleId)")
                    if let app = appRepository.getByBundleId(bundleId) {
                        sourcePath = app.sourcePath
                        appRepository.updateLastUsed(bundleId: bundleId)
                    } else {
                        logger.warning("⚠️ [navigateCurrentTab] No applications found: \(bundleId)")
                        showActrOpenFailure(.packageNotFound, at: index, address: url)
                        return
                    }
                } else {
                    sourcePath = url.path
                    logger.notice("📂 [navigateCurrentTab] Navigator to Local Actrium Apply: \(sourcePath ?? "")")
                }

                // Load ACTR app into current tab
                if let path = sourcePath {
                    loadActrPackageIntoCurrentTab(from: URL(fileURLWithPath: path), tabIndex: index, address: url)
                }
                return
            }

            // 3. Package direct link (https URL pointing at an .actr archive):
            // enter the confirm-before-connect download flow instead of loading
            // it as a web page (15-B B1).
            if ActrPackageLinkPolicy.isPackageDownloadURL(url) {
                logger.notice("📦 [navigateCurrentTab] Package direct link: \(url.absoluteString)")
                let request = PendingPackageDownload(
                    url: url, tabId: currentTabId, reloadKey: tabs[index].reloadNonce, opensInNewTab: packageOpensInNewTab
                )
                // Cache hit for a previously downloaded link (15-B B2): the same
                // package reopens without downloading or re-extracting.
                if let digest = ActrPackageCache.cachedDigest(forDownloadURL: url) {
                    logger.notice("📦 [navigateCurrentTab] Cache hit, sha256=\(digest)")
                    if importACTRPackage(
                        from: ActrPackageCache.archiveURL(forDigest: digest),
                        knownDigest: digest,
                        download: request,
                        reportFailure: false
                    ) != nil { return }
                    ActrPackageCache.forgetDownloadURL(url, matchingDigest: digest)
                }
                pendingPackageDownload = request
                return
            }

            logger.notice("🌐 [navigateCurrentTab] Navigator to URL: \(url.absoluteString)")
            detachRealmFront(from: currentTabId)
            tabs[index].reloadNonce &+= 1
            // Update Tab Yes Web Contents
            tabs[index].url = url
            tabs[index].actrOpenFailure = nil
            tabs[index].title = url.host ?? url.absoluteString
            // Clear RN Relevant
            tabs[index].unifiedScript = nil
            tabs[index].capabilityManifestJSON = nil
            tabs[index].localStorageOrigin = nil
            tabs[index].localStoragePublisherIdentity = nil
            tabs[index].preparedLocalStorage = nil
            tabs[index].leftPanelScript = nil
            tabs[index].rightPanelScript = nil
            tabs[index].guestScript = nil
            tabs[index].guestExtractedPath = nil
            tabs[index].guestEntry = nil
            tabs[index].systemTabType = nil
            tabs[index].contractName = nil
            tabs[index].legacyActrBridge = false
            objectWillChange.send()
            persistBrowserPageSession()
        } else {
            // Try to load as app bundle ID directly
            logger.notice("📱 [navigateCurrentTab] Try as bundle ID Load: \(trimmed)")
            if let app = appRepository.getByBundleId(trimmed) {
                appRepository.updateLastUsed(bundleId: trimmed)
                loadActrPackageIntoCurrentTab(from: URL(fileURLWithPath: app.sourcePath), tabIndex: index)
            } else {
                logger.warning("⚠️ [navigateCurrentTab] No applications found: \(trimmed)")
            }
        }
    }

    // MARK: - Package Direct-Link Download (15-B B1)
    // confirm → download (size cap) → SHA-256 digest → hand over to the import pipeline.

    func confirmPendingPackageDownload() {
        guard let pending = pendingPackageDownload else { return }
        pendingPackageDownload = nil
        guard tabs.contains(where: pending.matches) else { return }
        beginPackageDownload(pending)
    }

    func cancelPendingPackageDownload() {
        pendingPackageDownload = nil
    }

    func cancelActivePackageDownload() {
        if let activePackageDownload {
            finishActrOpenRetry(activePackageDownload.id, tabId: activePackageDownload.pending.tabId)
        }
        packageDownloadTask?.cancel()
        packageDownloadTask = nil
        activePackageDownload = nil
    }

    private func cancelPackageDownload(for tabId: UUID) {
        if pendingPackageDownload?.tabId == tabId { cancelPendingPackageDownload() }
        if activePackageDownload?.pending.tabId == tabId { cancelActivePackageDownload() }
    }

    private func beginPackageDownload(_ pending: PendingPackageDownload) {
        if activePackageDownload != nil { cancelActivePackageDownload() }
        let active = ActivePackageDownload(pending: pending)
        activePackageDownload = active
        if !pending.opensInNewTab {
            startActrOpenRetry(active.id, tabId: pending.tabId, address: pending.url)
        }
        packageDownloadTask = Task { [weak self] in
            await self?.performPackageDownload(active)
        }
    }

    private func packageDownloadTarget(_ request: PendingPackageDownload) -> (replacement: UUID?, select: Bool)? {
        guard let source = tabs.first(where: request.matches) else { return nil }
        let isRetry = !request.opensInNewTab && source.url == request.url && source.actrOpenFailure != nil
        return (isRetry ? source.id : nil, currentTabId == source.id && actriumMode.isInFocusMode)
    }

    // MARK: - Instance Creation (15-B B6)

    private func offerInstanceCreation(
        for tab: Tab,
        packageTitle: String,
        packagePath: String,
        packageDigest: String,
        displayName: String?,
        permissions: [String]
    ) {
        guard pendingInstanceCreations[tab.id] == nil else { return }
        pendingInstanceCreations[tab.id] = PendingInstanceCreation(
            tabId: tab.id,
            packageTitle: packageTitle,
            packagePath: packagePath,
            packageDigest: packageDigest,
            displayName: displayName,
            permissions: permissions
        )
    }

    func cancelInstanceCreation(_ pending: PendingInstanceCreation) {
        guard pendingInstanceCreations[pending.tabId]?.id == pending.id else { return }
        pendingInstanceCreations.removeValue(forKey: pending.tabId)
    }

    // MARK: - Invite Code Redemption

    private func hasPendingInvite(_ code: String) -> Bool {
        pendingRealmInvites.contains(code: code) || realmRefreshes.values.contains { $0.inviteCode == code }
    }

    func cancelInviteRedeem(_ pending: PendingInviteRedeem) {
        guard pendingInviteRedeems[pending.tabId]?.id == pending.id else { return }
        pendingInviteRedeems.removeValue(forKey: pending.tabId)
        deferredRealmLinks.removeValue(forKey: pending.tabId)
    }

    func invalidateRealmNavigationForWindowClose() {
        for tabId in Array(realmRefreshes.keys) { cancelRealmRefresh(tabId) }
        deferredRealmLinks.removeAll()
        pendingInviteRedeems.removeAll()
    }

    func confirmInviteRedeem(_ pending: PendingInviteRedeem, code: String) {
        let trimmedCode = code.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedCode.isEmpty, !hasPendingInvite(trimmedCode),
              pendingInviteRedeems[pending.tabId]?.id == pending.id,
              let index = tabs.firstIndex(where: pending.matches) else { return }
        cancelInviteRedeem(pending)
        openRealmAddress(pending.uri, tabIndex: index, inviteText: trimmedCode, recordRealmVisit: true)
    }

    private func redeemQueuedInvite(
        _ admission: RealmJoinService.VerifiedProfile, invite: RealmJoinService.Invite, load: UUID,
        checkCurrent: @escaping @MainActor () throws -> Void,
        validateProfile: @escaping @MainActor (RealmJoinService.VerifiedProfile) throws -> Void
    ) async throws -> RealmJoinService.VerifiedProfile {
        defer { pendingRealmInvites.finish(load) }
        let previous = inviteRedemptionTail
        let task = Task { @MainActor in
            _ = await previous?.result
            let admitted = try await RealmJoinService.joinWithInvite(
                admission, invite: invite, label: Host.current().localizedName ?? "Mac",
                preferences: realmPreferences, exchange: inviteMembershipExchange,
                checkMembership: confirmRealmMembership, checkCurrent: checkCurrent, validateProfile: validateProfile,
                beforeExchange: { pendingRealmInvites.exchangeStarted(load) }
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

    func confirmInstanceCreation(_ pending: PendingInstanceCreation) {
        guard pendingInstanceCreations[pending.tabId]?.id == pending.id else { return }
        pendingInstanceCreations.removeValue(forKey: pending.tabId)
        // The idempotency key covers retries within this single create; pressing
        // Creating again later means a new instance = a new key (15 §5).
        let idempotencyKey = UUID().uuidString
        Task { [weak self] in
            guard let self else { return }
            do {
                let handle = try await self.serviceInstanceStore.serviceCreate(
                    packagePath: pending.packagePath,
                    packageDigest: pending.packageDigest,
                    displayName: pending.displayName,
                    idempotencyKey: idempotencyKey
                )
                self.applyInstanceAddress(pending: pending, handle: handle)
            } catch {
                // Red line (15-B): on failure the URI stays the package address —
                // no silent degradation, the tab keeps rendering the package.
                logger.error("❌ [InstanceCreation] failed: \(error.localizedDescription)")
            }
        }
    }

    /// URI replace (replace, not push, 04 §4): the address bar swaps to the instance
    /// address; back does not return to the confirm page (the shell address is
    /// state, not a navigation stack); history records only the final address.
    private func applyInstanceAddress(pending: PendingInstanceCreation, handle: ActrServiceHandle) {
        guard let index = tabs.firstIndex(where: { $0.id == pending.tabId }),
              let instanceURL = ActrInstanceAddress.instanceURL(actrId: handle.actrId)
        else { return }
        let oldURL = tabs[index].url?.absoluteString ?? "nil"
        tabs[index].url = instanceURL
        if let displayName = pending.displayName, !displayName.isEmpty {
            tabs[index].title = displayName
        }
        logger.notice(
            "🔁 [InstanceCreation] URI replace: \(oldURL) → \(instanceURL.absoluteString), actrId=\(handle.actrId)"
        )
        recordVisit(tabs[index])
        objectWillChange.send()
        persistBrowserPageSession()
    }

    private func performPackageDownload(_ active: ActivePackageDownload) async {
        defer { finishActrOpenRetry(active.id, tabId: active.pending.tabId) }
        do {
            let localURL = try await downloadArchive(active.pending.url)
            defer { try? FileManager.default.removeItem(at: localURL) }
            if activePackageDownload?.id == active.id {
                activePackageDownload?.phase = .verifying
            }
            let digest = try await ActrPackageDownloadService.sha256Digest(of: localURL)
            // User cancelled while verifying — keep the cancelled state.
            guard activePackageDownload?.id == active.id else { return }
            guard tabs.contains(where: active.pending.matches) else {
                activePackageDownload = nil
                return
            }
            logger.notice("✅ [PackageDownload] \(active.pending.filename) downloaded, sha256=\(digest)")

            // The import verifies the package before the link can reuse this digest.
            let cachedArchiveURL = try ActrPackageCache.installDownloadedArchive(at: localURL, digest: digest)
            activePackageDownload = nil
            if importACTRPackage(from: cachedArchiveURL, knownDigest: digest, download: active.pending) != nil {
                ActrPackageCache.rememberDownloadURL(active.pending.url, digest: digest)
            }
        } catch {
            // Download already cancelled/replaced by the user — keep the new state.
            guard activePackageDownload?.id == active.id else { return }
            logger.error("Package download failed: \(error)")
            activePackageDownload = nil
            showPackageImportFailure(.init(error, fallback: .downloadFailed), at: active.pending.url,
                                     replacingTabId: nil, download: active.pending)
        }
    }

    /// Load ACTR app into the current tab (in-place update, not creating new tab)
    /// Used by actro:// URL navigation to update current tab content
    private func loadActrPackageIntoCurrentTab(from fileURL: URL, tabIndex: Int, address: URL? = nil) {
        let resolvedURL = fileURL.standardizedFileURL
        let errorAddress = address ?? ActriumAppURLScheme.appURL(filePath: resolvedURL.path) ?? resolvedURL

        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: resolvedURL.path, isDirectory: &isDirectory) else {
            logger.error("❌ [loadActrPackageIntoCurrentTab] Path does not exist: \(resolvedURL.path)")
            showActrOpenFailure(.packageNotFound, at: tabIndex, address: errorAddress)
            return
        }

        let rootDir: URL
        if isDirectory.boolValue {
            rootDir = resolvedURL
        } else {
            // Package archive mode — digest-addressed cache (15-B B2, 05 §15).
            do {
                let digest = try ActrPackageDownloadService.sha256FileSync(at: resolvedURL)
                let archiveURL = try ActrPackageCache.installArchive(at: resolvedURL, digest: digest)
                rootDir = try ActrPackageCache.extractArchiveIfNeeded(archiveURL, digest: digest) {
                    try self.validateExtractedPackage(at: $0)
                }
            } catch {
                logger.error("❌ [loadActrPackageIntoCurrentTab] Unpressure failed: \(error.localizedDescription)")
                showActrOpenFailure(.init(error, fallback: .invalidPackage), at: tabIndex, address: errorAddress)
                return
            }
        }

        do {
            let manifestInfo = try readPackageManifest(fromRoot: rootDir, requireSignature: !isDirectory.boolValue)
            let tabTitle = manifestInfo.name ?? resolvedURL.deletingPathExtension().lastPathComponent

            // Register app if appId is provided.
            if let appId = manifestInfo.appId {
                let sourceType: AppSourceType = isDirectory.boolValue ? .localDev : .downloaded
                registerApp(
                    name: tabTitle,
                    bundleId: appId,
                    version: manifestInfo.version,
                    description: manifestInfo.description,
                    sourceType: sourceType,
                    sourcePath: resolvedURL.path,
                    icon: manifestInfo.icon
                )
            }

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

            // Construct actro:// URL for History and address bar
            let appURL: URL
            if let appId = manifestInfo.appId,
               let url = URL(string: "\(ActriumAppURLScheme.primary)://\(appId)") {
                appURL = url
            } else {
                // Local dev path: actro:///absolute/path
                appURL = ActriumAppURLScheme.appURL(filePath: resolvedURL.path) ?? resolvedURL
            }

            detachRealmFront(from: tabs[tabIndex].id)
            tabs[tabIndex].reloadNonce &+= 1
            // Update current tab in-place (like about: URL handling)
            logger.notice("📱 [loadActrPackageIntoCurrentTab] Update Current Tab: \(tabTitle), url=\(appURL.absoluteString)")

            tabs[tabIndex].title = tabTitle
            tabs[tabIndex].url = appURL
            let previousAppId = tabs[tabIndex].appId
            tabs[tabIndex].appId = manifestInfo.appId
            if previousAppId != manifestInfo.appId {
                CapabilityPermissionStore.shared.clearSessionGrants(tabId: tabs[tabIndex].id)
            }
            tabs[tabIndex].legacyActrBridge = ActriumApp.isLegacyActrBridgePackage(resolvedURL)
            tabs[tabIndex].systemTabType = nil
            tabs[tabIndex].actrOpenFailure = nil
            tabs[tabIndex].htmlContent = nil

            // Set scripts based on available content
            if let unified = unifiedScript {
                tabs[tabIndex].unifiedScript = unified
                tabs[tabIndex].leftPanelScript = nil
                tabs[tabIndex].rightPanelScript = nil
                tabs[tabIndex].guestScript = nil
            } else if leftPanelScript != nil || rightPanelScript != nil {
                tabs[tabIndex].unifiedScript = nil
                tabs[tabIndex].leftPanelScript = leftPanelScript
                tabs[tabIndex].rightPanelScript = rightPanelScript
                tabs[tabIndex].guestScript = nil
            } else {
                tabs[tabIndex].unifiedScript = nil
                tabs[tabIndex].leftPanelScript = nil
                tabs[tabIndex].rightPanelScript = nil
                tabs[tabIndex].guestScript = guestScript
            }

            tabs[tabIndex].contractName = manifestInfo.contractName
            tabs[tabIndex].contractVersion = manifestInfo.contractVersion
            tabs[tabIndex].verifiedAppName = manifestInfo.name
            tabs[tabIndex].permissions = manifestInfo.permissions
            tabs[tabIndex].capabilityManifestJSON = manifestInfo.capabilityManifestJSON
            tabs[tabIndex].localStorageOrigin = manifestInfo.storageOrigin(
                devDirectory: isDirectory.boolValue ? resolvedURL : nil
            )
            tabs[tabIndex].localStoragePublisherIdentity = nil
            tabs[tabIndex].preparedLocalStorage = nil
            tabs[tabIndex].leftPanelDefaultVisible = manifestInfo.leftPanelDefaultVisible
            tabs[tabIndex].rightPanelDefaultVisible = manifestInfo.rightPanelDefaultVisible

            // Archive-backed tabs retain their digest source for cache protection.
            // Only unified packages expose an entry to the renderer.
            tabs[tabIndex].guestExtractedPath = isDirectory.boolValue ? nil : rootDir.path
            tabs[tabIndex].guestEntry = !isDirectory.boolValue && unifiedScript != nil
                ? manifestInfo.unifiedScript
                : nil

            // Update panel visibility
            leftPanelVisibility[tabs[tabIndex].id] = manifestInfo.leftPanelDefaultVisible

            objectWillChange.send()
            persistBrowserPageSession()

            // Record History visit for ACTR app
            recordVisit(tabs[tabIndex])

        } catch {
            logger.error("❌ [loadActrPackageIntoCurrentTab] Loading failed: \(error.localizedDescription)")
            showActrOpenFailure(.init(error, fallback: .invalidPackage), at: tabIndex, address: errorAddress)
        }
    }

    private func openRealmAddress(
        _ input: String, tabIndex: Int, inviteText: String? = nil,
        opensInNewTab: Bool = false, recordRealmVisit: Bool
    ) {
        let sanitizedAddress = ActrLinkInvite.strippingInviteArgs(from: input)
        do {
            guard let linkAddress = sanitizedAddress else {
                throw ActrOpenFailure.invalidLink
            }
            let info = try ActriumCore.parseActrUri(
                uri: linkAddress, installationId: InstallationIdProvider.getOrCreate()
            )
            guard inviteText == nil || !info.isLocal else {
                throw ActrOpenFailure.invalidLink
            }
            let invite = info.isLocal ? nil : (inviteText.map(RealmJoinService.Invite.explicit)
                ?? ActrLinkInvite.invite(from: input).map(RealmJoinService.Invite.sharedLink))
            handleResolvedRealmLink(
                info, input: linkAddress, tabIndex: tabIndex, invite: invite,
                opensInNewTab: opensInNewTab, recordRealmVisit: recordRealmVisit
            )
        } catch {
            logger.warning("⚠️ [navigateCurrentTab] actr:// input rejected: \(error)")
            let index = localInstanceTabIndex(tabIndex, opensInNewTab: opensInNewTab)
            showActrOpenFailure(.init(error), at: index, address: sanitizedAddress.flatMap(URL.init(string:)))
        }
    }

    private func localInstanceTabIndex(_ index: Int, opensInNewTab: Bool) -> Int {
        guard opensInNewTab else { return index }
        addNewTab(focusAddressBar: false)
        return tabs.count - 1
    }

    /// Handle a sanitized Realm link already resolved by `ActriumCore.parseActrUri`
    /// (which delegates to `realm_link::open_realm_link` for ownership and
    /// dispatch). A local instance address focuses an open tab or recovers
    /// the instance through the instance store; a remote link kicks off
    /// authority/App Profile discovery, and the tab also updates to the
    /// resolved address.
    private func handleResolvedRealmLink(
        _ info: ActrUriInfo,
        input linkAddress: String,
        tabIndex: Int,
        invite: RealmJoinService.Invite? = nil,
        opensInNewTab: Bool = false,
        recordRealmVisit: Bool
    ) {
        // The core parser guarantees a RealmId for every resolved link.
        guard let realmId = info.realmId else { return }
        let realmDisplay: String
        if let serial = info.serial {
            realmDisplay = "\(serial).\(realmId)@\(info.domain)"
        } else {
            realmDisplay = "\(realmId)@\(info.domain)"
        }
        logger.notice("🔗 [navigateCurrentTab] Resolved actr:// link: \(realmDisplay), local=\(info.isLocal)")

        // 04 §3: a local instance address opens the same instance — focus it
        // when already open, otherwise recover it through the instance store.
        if info.isLocal {
            guard let address = URL(string: linkAddress) else { return }
            if let existing = tabs.first(where: { tab in
                tab.url == address && (
                    (tab.actrOpenFailure == nil && tab.bundleFingerprint != nil)
                        || realmRefreshes[tab.id]?.localInstance?.address == address
                )
            }) {
                switchToTab(id: existing.id)
                if recordRealmVisit {
                    if existing.bundleFingerprint != nil {
                        recordVisit(existing)
                    } else {
                        realmRefreshes[existing.id]?.localInstance?.recordVisit = true
                    }
                }
                return
            }
            let index = localInstanceTabIndex(tabIndex, opensInNewTab: opensInNewTab)
            restoreInstanceTab(address: address, title: realmDisplay, tabIndex: index, recordRealmVisit: recordRealmVisit)
            return
        }

        guard let address = URL(string: linkAddress),
              let discoveryURL = info.discoveryUrl, let url = URL(string: discoveryURL)
        else { return }
        let tab = tabs[tabIndex]
        cancelRealmRefresh(tab.id)
        discoverAuthority(
            url: url, domain: info.domain, realmId: realmId, address: address,
            title: realmDisplay, replacing: tab, invite: invite, recordRealmVisit: recordRealmVisit
        )
    }

    private func unloadRealmFront(at tabIndex: Int) {
        releaseTabRuntime(tabs[tabIndex].id, preserveRealmLoad: true)
        Self.clearRealmContent(&tabs[tabIndex])
    }

    private static func clearRealmContent(_ tab: inout Tab) {
        tab.localStorageOrigin = nil
        tab.localStoragePublisherIdentity = nil
        tab.preparedLocalStorage = nil
        tab.reloadNonce &+= 1
        tab.appId = nil
        tab.verifiedAppName = nil
        tab.systemTabType = nil
        tab.actrOpenFailure = nil
        tab.actrOpenRetryId = nil
        tab.htmlContent = nil
        tab.unifiedScript = nil
        tab.leftPanelScript = nil
        tab.rightPanelScript = nil
        tab.guestScript = nil
        tab.guestExtractedPath = nil
        tab.guestEntry = nil
        tab.contractName = nil
        tab.contractVersion = nil
        tab.capabilityManifestJSON = nil
        tab.permissions = []
        tab.serviceCallUrl = nil
        tab.legacyActrBridge = false
        tab.realmProfileSigner = nil
    }

    private func stopRetiredRealm(_ realmName: String) {
        redeemedRealms.remove(realmName)
        let installation = InstallationIdProvider.getOrCreate()
        let affected = tabs.indices.filter { index in
            guard let address = tabs[index].url, address.scheme?.lowercased() == "actr",
                  let link = try? ActriumCore.parseActrUri(
                    uri: address.absoluteString, installationId: installation
                  ), !link.isLocal, let realmId = link.realmId else { return false }
            return "\(realmId)@\(link.domain)" == realmName
        }
        stopRealmRuntimes(affected, failure: .realmRetired)
    }

    private func stopRevokedRealmRuntimes(domain: String, trustedKeys: Set<String>) {
        let suffix = "@\(domain)"
        let affected = tabs.indices.filter { index in
            guard tabs[index].url?.scheme?.lowercased() == "actr",
                  let signer = tabs[index].realmProfileSigner else { return false }
            return signer.realmName.hasSuffix(suffix) && !trustedKeys.contains(signer.keyId)
        }
        stopRealmRuntimes(affected, preserveRealmLoad: true, failure: .realmUnverified)
    }

    private func stopRealmRuntimes(
        _ affected: [Int], preserveRealmLoad: Bool = false, failure: ActrOpenFailure? = nil
    ) {
        guard !affected.isEmpty else { return }
        for index in affected {
            let tabId = tabs[index].id
            releaseTabRuntime(tabId, preserveRealmLoad: preserveRealmLoad)
            Self.clearRealmContent(&tabs[index])
            tabs[index].actrOpenFailure = failure
        }
        objectWillChange.send()
        persistBrowserPageSession()
    }

    private func cancelRealmRefresh(_ id: UUID) {
        guard let refresh = realmRefreshes.removeValue(forKey: id) else { return }
        finishActrOpenRetry(refresh.id, tabId: id)
        pendingRealmInvites.cancelBeforeExchange(refresh.id)
        refresh.task.cancel()
    }

    private func hasRunningRealmFront(_ tab: Tab, address: URL) -> Bool {
        guard tab.url == address, tab.actrOpenFailure == nil,
              case .reactNative = tab.contentType else { return false }
        return loadedRealmFronts[tab.id]?.address == address
    }

    /// Realm discovery (verification-funnel layer 1) followed by Realm
    /// Profile discovery (layer 2): fetch the authority descriptor, validate
    /// it, then fetch and verify the App Profile it points to. The package
    /// target that comes out feeds package acquisition: the archive digest is
    /// compared against the profile's authenticated `packageSha256` and the
    /// manifest signature is verified with the publisher keys from the
    /// profile funnel (15-B B3) before the package is cached, imported in the
    /// originating tab (same-tab replace) and its publisher keys pinned for
    /// restart restore.
    private func discoverAuthority(
        url: URL,
        domain: String,
        realmId: String,
        address: URL,
        title: String,
        replacing tab: Tab,
        invite: RealmJoinService.Invite? = nil,
        recordRealmVisit: Bool
    ) {
        let replacingTabId = tab.id
        // A restored or transferred deferred tab carries a user-visible title
        // from its previous session. Keep it until this activation finishes;
        // subsequent runtime title updates remain unrestricted.
        let deferredTitle = deferredRealmLinks[replacingTabId] == nil ? nil : tab.title
        let refreshId = UUID()
        startActrOpenRetry(refreshId, tabId: replacingTabId, address: address)
        let realmName = "\(realmId)@\(domain)"
        let reservations = pendingRealmInvites
        if let invite { reservations.register(refreshId, code: invite.code, for: realmName) }
        let task = Task { @MainActor [weak self] in
            defer { reservations.cancelBeforeExchange(refreshId) }
            guard let self else { return }
            defer {
                finishActrOpenRetry(refreshId, tabId: replacingTabId)
                if realmRefreshes[replacingTabId]?.id == refreshId {
                    realmRefreshes.removeValue(forKey: replacingTabId)
                    if pendingInviteRedeems[replacingTabId] == nil {
                        deferredRealmLinks.removeValue(forKey: replacingTabId)
                    }
                }
                openSelectedDeferredRealm()
            }
            var navigationNonce = tab.reloadNonce
            @MainActor func tabIndex() -> Int? {
                guard self.realmRefreshes[replacingTabId]?.id == refreshId else { return nil }
                return self.tabs.firstIndex {
                    $0.id == replacingTabId && $0.reloadNonce == navigationNonce
                }
            }
            @MainActor func checkCurrent() throws {
                try Task.checkCancellation()
                guard tabIndex() != nil else { throw CancellationError() }
            }
            let installedProfileName = "\(realmName)/\(replacingTabId.uuidString)"
            var candidateBinding: RealmServiceBinding?
            var bindingHandoff: RealmServiceBinding?
            defer {
                let candidate = candidateBinding
                let handoff = bindingHandoff
                Task {
                    // Always stop the replacement before restoring the old
                    // exclusive lease; successful replacement stops the old
                    // binding and makes this restoration a no-op.
                    if let candidate { await candidate.stop() }
                    if let handoff { try? await handoff.restoreAfterFailedLocalFrontReplacement() }
                }
            }
            do {
                let data = try await fetchRealmDocument(
                    url,
                    NSLocalizedString(
                        "The authority information was served over an insecure connection.",
                        comment: "Actr authority insecure transport error"))
                guard let body = String(data: data, encoding: .utf8) else {
                    throw NSError(
                        domain: "ActrDiscovery", code: 3,
                        userInfo: [NSLocalizedDescriptionKey: NSLocalizedString(
                            "The authority information is not valid text.",
                            comment: "Actr authority encoding error")])
                }

                try Task.checkCancellation()
                guard tabIndex() != nil else { return }
                let authority = try AppProfileStore.acceptPinnedAuthority(
                    body: body,
                    domain: domain,
                    realmName: realmName,
                    preferences: realmPreferences,
                    fallbackPins: readRealmTrust(.authority, name: domain)
                )
                try saveRealmTrust(authority.pinsJson, .authority, name: domain)
                let descriptor = authority.descriptor
                // Authority revocation can stop the old renderer during discovery.
                guard realmRefreshes[replacingTabId]?.id == refreshId,
                      let refreshed = tabs.first(where: { $0.id == replacingTabId })
                else { return }
                navigationNonce = refreshed.reloadNonce
                let activeKeys = descriptor.signingKeys.filter { $0.status == "active" }
                logger.notice("🌐 [navigateCurrentTab] Authority accepted for \(domain): apps=\(descriptor.appsHref), keys sequence=\(descriptor.keysSequence), active keys=\(activeKeys.count)")

                // App Profile discovery: GET <apps_href>/<app_id>.
                var profilePath = descriptor.appsHref
                if profilePath.hasSuffix("/") { profilePath.removeLast() }
                profilePath += "/\(realmId)"
                guard let profileURL = URL(string: profilePath) else {
                    throw NSError(
                        domain: "ActrDiscovery", code: 4,
                        userInfo: [NSLocalizedDescriptionKey: String(
                            format: NSLocalizedString(
                                "The App Profile location '%@' is invalid.",
                                comment: "Actr app profile URL error"),
                            profilePath)])
                }
                let savedInstalledProfile = try? readRealmTrust(.installedProfile, name: installedProfileName)
                var guardedAuthority = (pins: authority.pinsJson, signedKeys: authority.signedKeysJson)
                var verifiedUpdate: AppProfileUpdateInfo?
                @MainActor func validateProfile(_ data: Data) throws {
                    guard let document = String(data: data, encoding: .utf8) else {
                        throw CoreError.AppProfileInvalid(message: "The App Profile is not valid text.")
                    }
                    guard let pinned = AppProfileStore.pinnedAuthority(for: realmName, preferences: self.realmPreferences),
                          try self.readRealmTrust(.authority, name: domain) == pinned.pins else { throw CancellationError() }
                    verifiedUpdate = try ActriumCore.acceptAppProfileUpdate(
                        body: document, realmName: realmName, signingKeysJson: pinned.signedKeys,
                        previousStateJson: self.readRealmTrust(.profile, name: realmName),
                        authorityPinsJson: pinned.pins, installedProfileJson: savedInstalledProfile
                    )
                    guardedAuthority = pinned
                }

                var admission: RealmJoinService.VerifiedProfile
                do {
                    admission = try await RealmJoinService.resolveProfile(
                        at: profileURL, realmName: realmName, signingKeysJSON: descriptor.signingKeysJson,
                        preferences: realmPreferences,
                        fetch: {
                            try await self.fetchRealmDocument(
                                $0,
                                NSLocalizedString(
                                    "The App Profile was served over an insecure connection.",
                                    comment: "Actr realm profile insecure transport error"))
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
                        try saveRealmTrust(retired.stateJson, .profile, name: realmName)
                    }
                    throw CoreError.RealmRetired(message: name)
                }
                guard let initial = verifiedUpdate, initial.profile != nil else { return }
                try saveRealmTrust(initial.stateJson, .profile, name: realmName)
                @MainActor func profileIsCurrent() throws -> Bool {
                    guard let verifiedUpdate, tabIndex() != nil,
                          AppProfileStore.isCurrent(admission.accepted, preferences: self.realmPreferences),
                          try self.readRealmTrust(.authority, name: domain) == guardedAuthority.pins,
                          try self.readRealmTrust(.profile, name: realmName) == verifiedUpdate.stateJson
                    else { return false }
                    return true
                }

                let admitted: Bool
                if let invite {
                    admission = try await redeemQueuedInvite(
                        admission, invite: invite, load: refreshId, checkCurrent: checkCurrent,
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
                    admitted = true
                } else if admission.isOpen {
                    await pendingRealmInvites.wait(for: realmName)
                    try checkCurrent()
                    if try !profileIsCurrent() {
                        // A competing navigation — typically an invite exchange
                        // for the same Realm — accepted a newer Profile while
                        // this link waited its turn. Adopt that verified
                        // snapshot instead of silently dropping the navigation.
                        logger.notice("🔗 [navigateCurrentTab] Profile advanced while waiting for an invite; re-verifying \(realmName)")
                        guard let latest = try AppProfileStore.currentRealm(realmName, preferences: realmPreferences)
                        else {
                            throw NSError(
                                domain: "ActrDiscovery", code: 26,
                                userInfo: [NSLocalizedDescriptionKey: NSLocalizedString(
                                    "The App Profile changed while this link was waiting. Please try again.",
                                    comment: "Actr realm profile advanced while waiting error")])
                        }
                        try validateProfile(latest.body)
                        guard let refreshed = verifiedUpdate, refreshed.profile != nil else { return }
                        try saveRealmTrust(refreshed.stateJson, .profile, name: realmName)
                        let refreshedAdmission = try RealmJoinService.VerifiedProfile(
                            body: latest.body, accepted: latest.accepted)
                        guard refreshedAdmission.isOpen else {
                            throw NSError(
                                domain: "ActrDiscovery", code: 26,
                                userInfo: [NSLocalizedDescriptionKey: NSLocalizedString(
                                    "The App Profile changed while this link was waiting. Please try again.",
                                    comment: "Actr realm profile advanced while waiting error")])
                        }
                        admission = refreshedAdmission
                        guard try profileIsCurrent() else {
                            throw NSError(
                                domain: "ActrDiscovery", code: 26,
                                userInfo: [NSLocalizedDescriptionKey: NSLocalizedString(
                                    "The App Profile changed while this link was waiting. Please try again.",
                                    comment: "Actr realm profile advanced while waiting error")])
                        }
                    }
                    try await joinOpenRealm(admission)
                    admitted = true
                } else {
                    admitted = try await confirmRealmMembership(admission)
                }

                try Task.checkCancellation()
                guard try profileIsCurrent() else { return }
                guard admitted else {
                    pendingInviteRedeems[replacingTabId] = PendingInviteRedeem(
                        tabId: replacingTabId, navigationNonce: navigationNonce,
                        uri: address.absoluteString, domain: domain
                    )
                    return
                }
                markRedeemed(realmName)

                guard let accepted = verifiedUpdate, let profile = accepted.profile,
                      let index = tabIndex() else { return }
                let profileData = admission.body
                let profileBody = String(decoding: profileData, as: UTF8.self)
                // The signed Profile names this Realm instance; the Front manifest
                // names the application package and must not replace the instance title.
                let instanceTitle = profile.displayName.isEmpty ? title : profile.displayName
                let isLoadingTab = !hasRunningRealmFront(tabs[index], address: address)
                if isLoadingTab, localFrontApprovals[replacingTabId] == nil {
                    if tabs[index].actrOpenRetryId != refreshId {
                        unloadRealmFront(at: index)
                    }
                    tabs[index].title = deferredTitle ?? instanceTitle
                    tabs[index].url = address
                    navigationNonce = tabs[index].reloadNonce
                    objectWillChange.send()
                    persistBrowserPageSession()
                }

                let previous = loadedRealmFronts[replacingTabId]
                let available = RealmFrontSelection(
                    front: accepted.frontSelectionKey, service: accepted.serviceSelectionKey,
                    applicationTemplateId: profile.applicationTemplateId
                )
                let installedBody = previous == nil ? savedInstalledProfile : nil
                let installed = installedBody.flatMap { body in
                    try? ActriumCore.acceptAppProfileUpdate(
                        body: body, realmName: realmName, signingKeysJson: guardedAuthority.signedKeys,
                        previousStateJson: nil, authorityPinsJson: guardedAuthority.pins, installedProfileJson: nil
                    )
                }
                let installedSelection: RealmFrontSelection? = installed.flatMap { snapshot in
                    guard let profile = snapshot.profile else { return nil }
                    return RealmFrontSelection(
                        front: snapshot.frontSelectionKey, service: snapshot.serviceSelectionKey,
                        applicationTemplateId: profile.applicationTemplateId
                    )
                }
                let front = profile.packages.first { $0.reference == profile.frontPackage }
                let reloadLocalFront = localFrontApprovals[replacingTabId] != nil && front?.localPath != nil
                let loadedFront = LoadedRealmFront(address: address, selection: available)
                let prepareService: Bool
                switch RealmFrontRefreshAction(
                    running: previous?.selection,
                    installed: installedSelection,
                    available: available,
                    reloadLocalFront: reloadLocalFront
                ) {
                case .keepRunning:
                    let bindings = RealmServiceBindings.shared
                    if let activeBinding = bindings.binding(for: replacingTabId) {
                        let connection = try RealmServiceBinding.Connection(
                            profile: profile, verifiedProfileBody: profileData
                        )
                        if connection != activeBinding.connection {
                            bindingHandoff = activeBinding
                            try await activeBinding.suspendForLocalFrontReplacement()
                            let replacement = try await activeBinding.replacingConnection(connection, profile: profile)
                            candidateBinding = replacement
                            try await replacement.prepareForSwitch()
                            let replaced = try await bindings.replaceConnection(
                                activeBinding, with: replacement, tabId: replacingTabId
                            ) {
                                try profileIsCurrent()
                            }
                            guard replaced else { return }
                            candidateBinding = nil
                            logger.notice("Realm \(realmName): refreshed Service connection at Profile sequence \(profile.sequence)")
                        }
                    }
                    loadedRealmFronts[replacingTabId] = loadedFront
                    if let index = tabIndex() { tabs[index].realmProfileSigner = (realmName, accepted.signingKeyId) }
                    try saveRealmTrust(profileBody, .installedProfile, name: installedProfileName)
                    if let index = tabIndex() { recordVisit(tabs[index], when: recordRealmVisit) }
                    return
                case .loadAvailable(let needsPreparation):
                    prepareService = needsPreparation
                }
                logger.notice("📄 [navigateCurrentTab] App Profile accepted: \(profile.displayName) (\(profile.realmName)), sequence=\(profile.sequence), package=\(profile.packageHref)")

                let publisher = try await realmPublisher(for: profile.packageType)
                try Task.checkCancellation()
                guard try profileIsCurrent() else { return }
                guard let publisherIdentity = publisher.storageIdentity else {
                    throw GuestLocalStorageError.InvalidPublisher(message: "Verified Publisher identity is missing.")
                }
                let publisherDomain = publisher.domain
                if let front, let localPath = front.localPath {
                    let selectedProfile = AppProfileStore.AcceptedRealm(info: profile, signingKeyId: accepted.signingKeyId)
                    if let installedTabId = try await loadLocalRealmFront(
                        front, policy: localPath, accepted: selectedProfile, profileData: profileData,
                        publisher: publisher, publisherIdentity: publisherIdentity,
                        address: address.absoluteString, tabId: replacingTabId,
                        isCurrent: { (try? profileIsCurrent()) == true }
                    ) {
                        loadedRealmFronts[installedTabId] = loadedFront
                        if let index = tabs.firstIndex(where: { $0.id == installedTabId }) {
                            tabs[index].title = deferredTitle ?? instanceTitle
                            recordVisit(tabs[index], when: recordRealmVisit)
                            persistBrowserPageSession()
                        }
                        let installedName = "\(realmName)/\(installedTabId.uuidString)"
                        do {
                            try saveRealmTrust(profileBody, .installedProfile, name: installedName)
                        } catch {
                            logger.warning("Realm \(realmName): could not save installed Profile: \(error)")
                        }
                    }
                    return
                }
                let packageKeys = publisher.packageSigningKeys

                let digest = profile.packageSha256.lowercased()
                guard ActrPackageCache.isValidDigest(digest) else {
                    throw CoreError.AppProfileInvalid(message: "The Front package digest is invalid.")
                }
                let publisherKeys = publisher.fixedArchiveVerificationKeys
                let cachedArchiveURL = ActrPackageCache.archiveURL(forDigest: digest)
                let verified: VerifiedRealmFront
                if let cached = try? Self.verifyRealmFront(at: cachedArchiveURL, profile: profile, publisherKeys: publisherKeys) {
                    verified = cached
                } else {
                    guard let packageURL = URL(string: profile.packageHref),
                          packageURL.scheme?.lowercased() == "https" else {
                        throw NSError(
                            domain: "ActrDiscovery", code: 10,
                            userInfo: [NSLocalizedDescriptionKey: NSLocalizedString(
                                "The package location is invalid.",
                                comment: "Actr package URL error")])
                    }
                    let downloadedURL = try await downloadArchive(packageURL)
                    defer { try? FileManager.default.removeItem(at: downloadedURL) }
                    let actualDigest = try await ActrPackageDownloadService.sha256Digest(of: downloadedURL)
                    guard actualDigest == digest else {
                        logger.warning("Realm \(realmName): the Front archive does not match the signed digest.")
                        throw ActrOpenFailure.digestMismatch
                    }
                    verified = try Self.verifyRealmFront(at: downloadedURL, profile: profile, publisherKeys: publisherKeys)
                    _ = try ActrPackageCache.installArchive(at: downloadedURL, digest: digest, replacingRejectedArchive: true)
                    ActrPackageCache.rememberDownloadURL(packageURL, digest: digest)
                }
                logger.notice("🔐 [navigateCurrentTab] Verified Realm Front \(profile.packageType) for Service \(profile.serviceType)")

                // Verify the manifest signature with the publisher keys the
                // profile funnel authenticated, then pin them per publisher
                // domain so a restart restore re-verifies with the same keys.
                let frontDirectory = try ActrPackageCache.extractArchiveIfNeeded(cachedArchiveURL, digest: digest) {
                    try self.validateExtractedPackage(
                        at: $0,
                        requireSignature: true,
                        additionalTrustedKeys: publisherKeys
                    )
                }
                ActrPackageTrustStore.recordVerifiedPublisherKeys(
                    domain: publisherDomain,
                    keys: packageKeys.compactMap { key in
                        guard let data = Data(base64Encoded: key.publicKeyBase64),
                              data.count == 32
                        else { return nil }
                        return ActrPackageTrustStore.TrustedKey(
                            publicKey: data,
                            keyId: key.id,
                            origin: "discovery:\(publisherDomain)"
                        )
                    }
                )
                logger.notice("🔐 [navigateCurrentTab] Package verified: digest matches the App Profile, manifest signature verified with \(publisherKeys.count) publisher key(s)")

                let manifest = try readPackageManifest(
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
                if prepareService, let candidateBinding {
                    if let activeBinding = RealmServiceBindings.shared.binding(for: replacingTabId) {
                        bindingHandoff = activeBinding
                        try await activeBinding.suspendForLocalFrontReplacement()
                    }
                    try await candidateBinding.prepareForSwitch()
                }
                guard try profileIsCurrent(), let storageIndex = tabIndex() else { return }
                let preparedStorage = try await RendererProcessPool.shared.prepareLocalStorage(
                    tabId: replacingTabId, reloadKey: tabs[storageIndex].reloadNonce,
                    origin: manifest.storageOrigin(devDirectory: nil, applicationTemplateId: profile.applicationTemplateId),
                    publisherIdentity: publisherIdentity,
                    manifest: manifest.capabilityManifestJSON, permissions: manifest.permissions
                )
                try Task.checkCancellation()
                guard try profileIsCurrent() else { return }
                try await AppProfileStore.withPublisherKeys([
                    .init(publicKey: verified.trustedKey, domain: publisherDomain)
                ], database: guestStorageDatabase) {
                    try Task.checkCancellation()
                    guard try profileIsCurrent() else { return }
                    guard importACTRPackage(
                        from: cachedArchiveURL,
                        knownDigest: digest,
                        presentInstanceCreation: false,
                        requireSignature: true,
                        additionalTrustedKeys: publisherKeys,
                        publisherStorageIdentity: publisherIdentity,
                        storageApplicationTemplateId: profile.applicationTemplateId,
                        preparedLocalStorage: preparedStorage,
                        replacingTabId: replacingTabId,
                        realmAddress: address,
                        reportFailure: false
                    ) != nil else {
                        throw CoreError.AppProfileInvalid(message: "Could not load the verified Front")
                    }
                    CapabilityPermissionStore.shared.clearSessionGrants(tabId: replacingTabId)
                    if let binding = candidateBinding {
                        RealmServiceBindings.shared.attach(binding, to: replacingTabId)
                        candidateBinding = nil
                    } else {
                        RealmServiceBindings.shared.remove(replacingTabId)
                    }
                    localFrontApprovals.removeValue(forKey: replacingTabId)
                    loadedRealmFronts[replacingTabId] = loadedFront
                    if let index = tabs.firstIndex(where: { $0.id == replacingTabId }) {
                        tabs[index].realmProfileSigner = (realmName, accepted.signingKeyId)
                        tabs[index].title = deferredTitle ?? instanceTitle
                        recordVisit(tabs[index], when: recordRealmVisit)
                    }
                    do {
                        try saveRealmTrust(profileBody, .installedProfile, name: installedProfileName)
                    } catch {
                        logger.warning("Realm \(realmName): could not save installed Profile: \(error)")
                    }
                    logger.notice("Realm \(realmName): activated Front \(profile.packageType), Profile sequence \(profile.sequence), digest \(digest)")
                    objectWillChange.send()
                    persistBrowserPageSession()
                    schedulePackageCacheEviction()
                }
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled, let index = tabIndex() else { return }
                logger.warning("Realm \(realmName): Front refresh failed: \(error)")
                let failure = ActrOpenFailure(error)
                if failure == .realmRetired || !hasRunningRealmFront(tabs[index], address: address) {
                    showActrOpenFailure(failure, at: index, address: address, title: deferredTitle ?? title)
                }
            }
        }
        realmRefreshes[replacingTabId] = (refreshId, task, invite?.code, nil)
    }

    private func realmPublisher(for actrType: String) async throws -> PublisherProfileInfo {
        guard let domain = actrType.split(separator: "/").first.map(String.init),
              let url = URL(string: "https://\(domain)/.well-known/actr") else {
            throw RealmServiceError(message: "The package type does not name a Publisher domain.")
        }
        let data = try await fetchRealmDocument(
            url,
            NSLocalizedString(
                "The publisher information was served over an insecure connection.",
                comment: "Actr publisher insecure transport error")
        )
        guard let body = String(data: data, encoding: .utf8) else {
            throw RealmServiceError(message: "The Publisher information is not valid text.")
        }
        return try await AppProfileStore.acceptPublisher(
            body: body, domain: domain, preferences: realmPreferences, database: guestStorageDatabase,
            fallbackPins: { try self.readRealmTrust(.publisher, name: domain) }
        )
    }

    private func loadLocalRealmFront(
        _ front: RealmPackageInfo,
        policy: LocalRealmFront,
        accepted: AppProfileStore.AcceptedRealm,
        profileData: Data,
        publisher: PublisherProfileInfo,
        publisherIdentity: String,
        address: String,
        tabId: UUID,
        isCurrent: @MainActor () -> Bool
    ) async throws -> UUID? {
        let profile = accepted.info
        guard let trustedKey = publisher.verificationKey(for: policy) else {
            throw RealmServiceError(message: "The local Front signing key is no longer trusted for this package.")
        }
        guard let service = profile.packages.first(where: { $0.reference == profile.primaryPackage }),
              let sourceURL = URL(string: address) else {
            throw RealmServiceError(message: "The local Front needs a selected Service.")
        }
        let existing = localFrontApprovals[tabId]
        let scope = LocalFrontScope(
            realm: profile.realmName, provider: profile.providerId, issuer: profile.issuerUrl,
            front: front, service: service, publicKey: trustedKey
        )
        let file: LocalRealmFrontFile
        let archive: Data
        do {
            if let existing, existing.scope == scope {
                file = existing.file
            } else {
                guard isCurrent(), currentTabId == tabId else { throw CancellationError() }
                let rebuild = policy.allowRebuild
                    ? "Refresh can load new builds signed by this key from the approved file."
                    : "The archive must match the digest in the App Profile."
                let message = """
                    \(profile.realmName) requests the local Front \(front.href).
                    \(profile.packageType) · \(policy.signingKeyId)
                    \(rebuild)
                    """
                if front.href.hasPrefix("/") {
                    let alert = NSAlert()
                    alert.alertStyle = .warning
                    alert.messageText = "Open this local Realm Front?"
                    alert.informativeText = message
                    alert.addButton(withTitle: "Allow and Open")
                    alert.addButton(withTitle: "Cancel")
                    guard alert.runModal() == .alertFirstButtonReturn, isCurrent() else {
                        throw CancellationError()
                    }
                    let approvedPath = front.href
                    file = try await Task.detached {
                        try LocalRealmFrontFile(approvedAbsolutePath: approvedPath)
                    }.value
                } else {
                    guard let packageType = UTType(filenameExtension: "actr") else {
                        throw RealmServiceError(message: "The local Front file type is unavailable.")
                    }
                    let panel = NSOpenPanel()
                    panel.title = "Choose the local Realm Front"
                    panel.message = message
                    panel.prompt = "Allow and Open"
                    panel.canChooseDirectories = false
                    panel.allowedContentTypes = [packageType]
                    guard let selectedURL = chooseLocalFrontFile(panel), isCurrent() else {
                        throw CancellationError()
                    }
                    file = try LocalRealmFrontFile(selectedURL: selectedURL)
                }
            }
            guard isCurrent() else { return nil }
            archive = try await Task.detached { try file.readArchive() }.value
        } catch let error as CocoaError where error.code == .fileReadNoSuchFile {
            let message = front.href.hasPrefix("/")
                ? "The local Front file was not found at \(front.href)."
                : "The selected local Front file was not found."
            throw RealmServiceError(message: message)
        } catch let error as CocoaError where error.code == .fileReadUnsupportedScheme {
            throw RealmServiceError(message: "Choose a regular local .actr file on a local volume without symbolic links.")
        } catch let error as CocoaError where error.code == .fileReadCorruptFile {
            throw RealmServiceError(message: "The local Front must be a nonempty regular .actr file of at most 64 MiB.")
        }
        guard isCurrent() else { return nil }

        let (verified, digest) = try await Task.detached {
            let info = try ActriumCore.verifyRealmFrontPackage(
                archive: archive, trustedPublicKey: trustedKey, profile: profile
            )
            return (info, Self.realmArchiveDigest(archive))
        }.value
        guard isCurrent() else { return nil }

        let staging = FileManager.default.temporaryDirectory
            .appendingPathComponent("realm-local-front-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: staging) }
        let stage = staging.appendingPathComponent("front.actr")
        try archive.write(to: stage, options: .atomic)
        let cached = try ActrPackageCache.installArchive(at: stage, digest: digest)
        let root = try ActrPackageCache.extractArchiveIfNeeded(cached, digest: digest) {
            try self.validateExtractedPackage(at: $0, requireSignature: true, additionalTrustedKeys: [trustedKey])
        }
        let manifest = try readPackageManifest(fromRoot: root, requireSignature: true, additionalTrustedKeys: [trustedKey])
        guard let entry = manifest.unifiedScript,
              let script = String(data: verified.workloadBytes, encoding: .utf8),
              let capabilities = manifest.capabilityManifestJSON else {
            throw RealmServiceError(message: "The local Front needs a Keel Guest and capability manifest.")
        }
        let serviceType = try ActrBindings.verifyRealmFront(
            frontArchive: archive, trustedPublicKey: trustedKey,
            frontType: profile.packageType, serviceType: profile.serviceType
        )
        let binding = try Self.serviceBindingForDeclaredCapabilities(capabilities) { capabilities in
            let sessionMetadata = try ActrBindings.actriumSessionMetadataForFront(
                frontArchive: archive,
                trustedFrontKey: trustedKey,
                serviceType: serviceType,
                servicePackageDigestHex: service.sha256
            )
            return try RealmServiceBinding(
                profile: profile, verifiedProfileBody: profileData, front: archive,
                metadata: sessionMetadata, trustedFrontKey: trustedKey, capabilitiesJSON: capabilities,
                permissions: manifest.permissions
            )
        }
        var installed = false
        defer {
            if !installed, let binding {
                Task { await binding.stop() }
            }
        }
        let publisherKeys: [AppProfileStore.KeyRequirement] = [
            .init(publicKey: trustedKey, domain: publisher.domain, localFront: policy)
        ]
        let previousBinding = RealmServiceBindings.shared.localFrontBinding(for: tabId)
        func rollbackLocalFrontHandoff() async {
            guard let binding else { return }
            // An unstructured task does not inherit cancellation from the switch.
            // Stop the new session first; otherwise restoring the old exclusive
            // lease would race a still-attached replacement. A newer switch may
            // have replaced the registry entry while this rollback was suspended.
            await Task {
                await binding.stop()
                guard let previousBinding,
                      RealmServiceBindings.shared.localFrontBinding(for: tabId) === previousBinding
                else { return }
                do {
                    try await previousBinding.restoreAfterFailedLocalFrontReplacement()
                } catch {
                    logger.error("⚠️ [LocalFront] Failed to restore the previous Service session: \(error)")
                }
            }.value
        }
        guard let storageIndex = tabs.firstIndex(where: { $0.id == tabId }) else { return nil }
        let storageOrigin = manifest.storageOrigin(devDirectory: nil, applicationTemplateId: profile.applicationTemplateId)
        let preparedStorage = try await RendererProcessPool.shared.prepareLocalStorage(
            tabId: tabId, reloadKey: tabs[storageIndex].reloadNonce,
            origin: storageOrigin, publisherIdentity: publisherIdentity,
            manifest: capabilities, permissions: manifest.permissions
        )
        try await AppProfileStore.requirePublisherKeys(publisherKeys, database: guestStorageDatabase)
        guard isCurrent() else { return nil }
        do {
            // Verification is complete before the old lease is released. The
            // old renderer remains usable again if the replacement cannot Attach.
            if let binding {
                try await previousBinding?.suspendForLocalFrontReplacement()
                try await binding.prepareLocalFront()
            }
        } catch {
            await rollbackLocalFrontHandoff()
            throw error
        }
        guard isCurrent() else {
            await rollbackLocalFrontHandoff()
            return nil
        }
        do {
            let activated: UUID? = try await AppProfileStore.withPublisherKeys(
                publisherKeys, database: guestStorageDatabase
            ) { () -> UUID? in
                guard isCurrent(), let index = tabs.firstIndex(where: { $0.id == tabId }) else {
                    return nil
                }

                // New renderer identity prevents late messages from the old Guest
                // from using the new binding or inheriting its approvals.
                var tab = Tab(
                    title: manifest.name ?? front.href, url: sourceURL,
                    appId: "actrium.local-front/\(profile.realmName)/\(digest)",
                    groupId: tabs[index].groupId, unifiedScript: script, guestExtractedPath: root.path,
                    guestEntry: entry, capabilityManifestJSON: capabilities,
                    localStorageOrigin: storageOrigin,
                    localStoragePublisherIdentity: publisherIdentity, preparedLocalStorage: preparedStorage,
                    contractName: manifest.contractName,
                    contractVersion: manifest.contractVersion, permissions: manifest.permissions,
                    leftPanelDefaultVisible: manifest.leftPanelDefaultVisible,
                    rightPanelDefaultVisible: manifest.rightPanelDefaultVisible, backgroundColor: manifest.themeColor,
                    verifiedAppName: manifest.name ?? front.href
                )
                tab.realmProfileSigner = (profile.realmName, accepted.signingKeyId)
                let position = tabSlotPositions.removeValue(forKey: tabId) ?? index
                releaseTabRuntime(tabId, preserveRealmLoad: true)
                leftPanelVisibility[tabId] = nil
                if let binding {
                    RealmServiceBindings.shared.attach(binding, to: tab.id)
                }
                localFrontApprovals[tab.id] = LocalFrontApproval(scope: scope, file: file)
                tabSlotPositions[tab.id] = position
                leftPanelVisibility[tab.id] = manifest.leftPanelDefaultVisible
                tabs[index] = tab
                if currentTabId == tabId {
                    currentTabId = tab.id
                    if actriumMode.isInFocusMode { actriumMode = .focus(tabId: tab.id) }
                }
                installed = true
                persistBrowserPageSession()
                schedulePackageCacheEviction()
                return tab.id
            }
            if activated == nil {
                await rollbackLocalFrontHandoff()
            }
            return activated
        } catch {
            await rollbackLocalFrontHandoff()
            throw error
        }
    }

    private struct ServiceCapabilityManifest: Decodable {
        struct Module: Decodable {
            let rpc: [String]?
            let events: [String]?
        }
        let hostModules: [String: Module]
    }

    /// Internal for downloaded and local Front regression tests. Attach metadata
    /// and the Service binding are constructed only for declared Service RPCs or events.
    nonisolated static func serviceBindingForDeclaredCapabilities<ServiceBinding>(
        _ capabilitiesJSON: String?,
        make: (String) throws -> ServiceBinding
    ) throws -> ServiceBinding? {
        guard let capabilitiesJSON else { return nil }
        let capabilities = try JSONDecoder().decode(
            ServiceCapabilityManifest.self,
            from: Data(capabilitiesJSON.utf8)
        )
        let service = capabilities.hostModules["service"] ?? capabilities.hostModules["host:service"]
        let hasRoutes = service?.rpc?.isEmpty == false
        let hasEvents = service?.events?.isEmpty == false
        guard hasRoutes || hasEvents else { return nil }
        return try make(capabilitiesJSON)
    }

    nonisolated private static func realmArchiveDigest(_ bytes: Data) -> String {
        SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
    }

    /// Transport checks shared by every discovery fetch.
    private static func requireSuccess(_ response: URLResponse, insecureMessage: String) throws {
        guard let http = response as? HTTPURLResponse,
              (200 ..< 300).contains(http.statusCode) else {
            let status = (response as? HTTPURLResponse)?.statusCode ?? -1
            throw NSError(
                domain: "ActrDiscovery", code: 20,
                userInfo: [NSLocalizedDescriptionKey: String(
                    format: NSLocalizedString(
                        "The request failed (HTTP %ld).",
                        comment: "Actr fetch failure"),
                    status)])
        }
        guard response.url?.scheme?.lowercased() == "https" else {
            throw NSError(
                domain: "ActrDiscovery", code: 21,
                userInfo: [NSLocalizedDescriptionKey: insecureMessage])
        }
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
        guard let key = publisherKeys.first(where: {
            (try? ActriumCore.verifyRealmFrontPackage(archive: bytes, trustedPublicKey: $0, profile: profile)) != nil
        }) else {
            throw ActrOpenFailure.verificationFailed
        }
        do {
            let serviceType = try ActrBindings.verifyRealmFront(
                frontArchive: bytes, trustedPublicKey: key, frontType: profile.packageType, serviceType: profile.serviceType
            )
            return VerifiedRealmFront(bytes: bytes, trustedKey: key, serviceType: serviceType)
        } catch {
            logger.warning("Realm Front verification failed: \(error)")
            throw ActrOpenFailure.verificationFailed
        }
    }

    private func readRealmTrust(_ kind: RealmFrontTrustStore.Kind, name: String) throws -> String? {
        try RealmFrontTrustStore.read(kind, name: name, directory: realmTrustDirectory)
    }

    private func saveRealmTrust(_ value: String, _ kind: RealmFrontTrustStore.Kind, name: String) throws {
        try RealmFrontTrustStore.save(value, kind, name: name, directory: realmTrustDirectory)
    }

    /// Small bounded fetch for discovery documents (authority descriptor,
    /// App Profile, Publisher Profile): 2xx + HTTPS via `requireSuccess`,
    /// and a size cap so a hostile endpoint cannot exhaust memory.
    private static func fetchBoundedDocument(
        from url: URL,
        insecureMessage: String
    ) async throws -> Data {
        var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 30)
        request.setValue("no-cache", forHTTPHeaderField: "Cache-Control")
        let (data, response) = try await URLSession.shared.data(for: request)
        try requireSuccess(response, insecureMessage: insecureMessage)
        let maxBytes = 4 * 1024 * 1024
        guard data.count <= maxBytes else {
            throw NSError(
                domain: "ActrDiscovery", code: 26,
                userInfo: [NSLocalizedDescriptionKey: NSLocalizedString(
                    "The discovery document exceeds the size limit.",
                    comment: "Actr discovery document size error")])
        }
        return data
    }

    private func showActrOpenFailure(_ failure: ActrOpenFailure, at index: Int, address: URL?, title: String? = nil) {
        unloadRealmFront(at: index)
        tabs[index].actrOpenFailure = failure
        tabs[index].url = address
        tabs[index].title = title ?? NSLocalizedString("Could Not Open Application", comment: "ACTR error tab title")
        objectWillChange.send()
        persistBrowserPageSession()
    }

    @discardableResult
    private func startActrOpenRetry(_ id: UUID, tabId: UUID, address: URL) -> Bool {
        guard let index = tabs.firstIndex(where: { $0.id == tabId }),
              tabs[index].url == address, tabs[index].actrOpenFailure != nil else { return false }
        tabs[index].actrOpenRetryId = id
        return true
    }

    private func finishActrOpenRetry(_ id: UUID, tabId: UUID) {
        guard let index = tabs.firstIndex(where: { $0.id == tabId && $0.actrOpenRetryId == id }) else { return }
        tabs[index].actrOpenRetryId = nil
    }

    /// Checks whether input is a local file path
    func isLocalFilePath(_ input: String) -> Bool {
        // actro://... may itself point at an .actr archive. It must be parsed as
        // an application URL instead of being treated as a literal filesystem path.
        if ActriumAppURLScheme.hasSupportedPrefix(input) {
            return false
        }
        let scheme = URLComponents(string: input)?.scheme?.lowercased()
        if scheme == "actr" || scheme == "https" || scheme == "http" {
            return false
        }
        // Here. / The first is the absolute path.
        if input.hasPrefix("/") {
            return true
        }
        // Here. ~ Start with a user directory
        if input.hasPrefix("~") {
            return true
        }
        // Here. file:// Start
        if input.hasPrefix("file://") {
            return true
        }
        // Here. .actr End
        if input.hasSuffix(".actr") {
            return true
        }
        return false
    }

    /// Parsing URL String
    /// - If about:/http/https/actrium, Directly decipher
    /// - If it looks like a domain name (includes) . and does not contain spaces) add https:// Prefix
    func parseURL(_ input: String) -> URL? {
        // It's complete. URL (http/https/about/actrium)
        let scheme = URLComponents(string: input)?.scheme?.lowercased()
        if scheme == "http" || scheme == "https" ||
           input.hasPrefix("about:") ||
           ActriumAppURLScheme.hasSupportedPrefix(input) {
            return URL(string: input)
        }

        // Looks like a domain name (includes) . and does not contain spaces)
        if input.contains(".") && !input.contains(" ") {
            return URL(string: "https://\(input)")
        }

        // Fallback: treat as search query using configured search engine
        return SearchEngine.current.searchURL(for: input)
    }

    func closeCurrentTab() {
        guard let id = currentTabId else { return }
        closeTab(id: id)
    }

    // MARK: - Web Navigation

    /// Check if current web tab can go back
    var canGoBack: Bool {
        guard let tabId = currentTabId else { return false }
        return WebViewHolderManager.shared.existingHolder(for: tabId)?.canGoBack ?? false
    }

    /// Check if current web tab can go forward
    var canGoForward: Bool {
        guard let tabId = currentTabId else { return false }
        return WebViewHolderManager.shared.existingHolder(for: tabId)?.canGoForward ?? false
    }

    /// Navigate back in web history
    func goBack() {
        guard let tabId = currentTabId,
              let holder = WebViewHolderManager.shared.existingHolder(for: tabId), holder.canGoBack else { return }
        webTabDidActivateLink(tabId)
        holder.goBack()
    }

    /// Navigate forward in web history
    func goForward() {
        guard let tabId = currentTabId,
              let holder = WebViewHolderManager.shared.existingHolder(for: tabId), holder.canGoForward else { return }
        webTabDidActivateLink(tabId)
        holder.goForward()
    }

    /// Reload the current tab (web page or .actr package)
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

        if tabs[index].actrOpenFailure != nil {
            if sourceURL.isFileURL {
                importACTRPackage(from: sourceURL, replacingTabId: id)
            } else {
                navigateCurrentTab(to: sourceURL.absoluteString, fromAddressBar: true, recordRealmVisit: false)
            }
            return
        }

        if tabs[index].systemTabType != nil {
            tabs[index].reloadNonce &+= 1
            return
        }

        // For web content (http/https), use WebView's reload
        if sourceURL.scheme == "http" || sourceURL.scheme == "https" {
            logger.notice("🔄 [reloadCurrentTab] Web Content, Call WebView reload")
            // A user-requested reload supersedes a pending Realm load, just
            // like toolbar Back/Forward. Script-driven location.reload()
            // never reaches this path, so it cannot cancel the load.
            webTabDidActivateLink(id)
            WebViewHolderManager.shared.existingHolder(for: id)?.reload(fallbackURL: sourceURL)
            return
        }

        if sourceURL.scheme?.lowercased() == "actr",
           let info = try? ActriumCore.parseActrUri(
               uri: sourceURL.absoluteString, installationId: InstallationIdProvider.getOrCreate()
           ) {
            if tabs[index].bundleFingerprint != nil {
                tabs[index].reloadNonce &+= 1
            }
            if info.isLocal {
                if tabs[index].bundleFingerprint == nil {
                    restoreInstanceTab(address: sourceURL, title: tabs[index].title, tabIndex: index)
                }
                return
            }
            if localFrontApprovals[id] != nil {
                handleResolvedRealmLink(info, input: sourceURL.absoluteString, tabIndex: index, recordRealmVisit: false)
            } else {
                navigateCurrentTab(to: sourceURL.absoluteString, recordRealmVisit: false)
            }
            return
        }

        logger.debug("🔄 [reloadCurrentTab] Local package, read again")

        // Re-read the .actr package
        let resolvedURL: URL
        if ActriumAppURLScheme.isSupported(sourceURL.scheme) {
            guard let path = appSourcePath(for: sourceURL) else {
                showActrOpenFailure(.packageNotFound, at: index, address: sourceURL)
                return
            }
            resolvedURL = URL(fileURLWithPath: path).standardizedFileURL
        } else {
            resolvedURL = sourceURL.standardizedFileURL
        }
        guard FileManager.default.fileExists(atPath: resolvedURL.path) else {
            logger.error(" [reloadCurrentTab] Source file does not exist:\(resolvedURL.path)")
            if ActriumAppURLScheme.isSupported(sourceURL.scheme) || resolvedURL.pathExtension.lowercased() == "actr" {
                showActrOpenFailure(.packageNotFound, at: index, address: sourceURL)
            }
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
            // Package archive mode — digest-addressed cache (15-B B2, 05 §15).
            do {
                let digest = try ActrPackageDownloadService.sha256FileSync(at: resolvedURL)
                let archiveURL = try ActrPackageCache.installArchive(at: resolvedURL, digest: digest)
                rootDir = try ActrPackageCache.extractArchiveIfNeeded(archiveURL, digest: digest) {
                    try self.validateExtractedPackage(at: $0)
                }
            } catch {
                logger.error(" [reloadCurrentTab] Depression failed:\(error.localizedDescription)")
                showActrOpenFailure(.init(error, fallback: .invalidPackage), at: index, address: sourceURL)
                return
            }
        }

        do {
            let manifestInfo = try readPackageManifest(fromRoot: rootDir, requireSignature: !isDirectory.boolValue)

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
            tabs[index].guestExtractedPath = isDirectory.boolValue ? nil : rootDir.path
            tabs[index].guestEntry = !isDirectory.boolValue && unifiedScript != nil
                ? manifestInfo.unifiedScript
                : nil
            tabs[index].appId = manifestInfo.appId
            tabs[index].contractName = manifestInfo.contractName
            tabs[index].contractVersion = manifestInfo.contractVersion
            tabs[index].verifiedAppName = manifestInfo.name
            tabs[index].permissions = manifestInfo.permissions
            tabs[index].capabilityManifestJSON = manifestInfo.capabilityManifestJSON
            tabs[index].localStorageOrigin = manifestInfo.storageOrigin(
                devDirectory: isDirectory.boolValue ? resolvedURL : nil
            )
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
            showActrOpenFailure(.init(error, fallback: .invalidPackage), at: index, address: sourceURL)
        }
    }

    /// Stop loading the current tab
    func stopCurrentTab() {
        guard let tabId = currentTabId else { return }
        WebViewHolderManager.shared.existingHolder(for: tabId)?.stopLoading()
    }

    // MARK: - Per-Tab Left Panel Visibility

    func isLeftPanelVisible(for tabId: UUID?) -> Bool {
        guard let id = tabId else { return true }
        let visible = leftPanelVisibility[id] ?? true
        logger.debug("🔍 [isLeftPanelVisible] Tab \(id.uuidString.prefix(8)): \(visible)")
        return visible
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

    private func schedulePackageCacheEviction() {
        guard let appDelegate = NSApplication.shared.delegate as? AppDelegate else { return }
        let protectedDigests = appDelegate.protectedPackageDigests()
        let cacheRootOverride = ActrPackageCache.rootOverrideForTesting
        Task.detached(priority: .utility) {
            ActrPackageCache.$rootOverrideForTesting.withValue(cacheRootOverride) {
                _ = ActrPackageCache.evictIfNeeded(protectedDigests: protectedDigests)
            }
        }
    }

    /// From Local .actr Package to create a new tab and load basic information.
    /// - Parameter presentInstanceCreation: archive imports present the instance
    ///   creation confirm sheet after rendering (15-B B6); restart restore passes
    ///   false — the instance already exists.
    /// - Parameter requireSignature: verify manifest.sig before importing an
    ///   archive (15-B B3). Pass false only for the download funnel while the
    ///   publisher-key verification step is still unwired; payload integrity is
    ///   still checked by the manifest reader.
    /// - Returns: the newly created runtime tab, or nil when the import failed.
    @discardableResult
    func importACTRPackage(
        from fileURL: URL,
        knownDigest: String? = nil,
        presentInstanceCreation: Bool = true,
        requireSignature: Bool = true,
        additionalTrustedKeys: [Data] = [],
        publisherStorageIdentity: String? = nil,
        storageApplicationTemplateId: String? = nil,
        preparedLocalStorage: PreparedLocalStorage? = nil,
        replacingTabId: UUID? = nil,
        realmAddress: URL? = nil,
        download: PendingPackageDownload? = nil,
        errorAddress: URL? = nil,
        reportFailure: Bool = true
    ) -> Tab? {
        let resolvedURL = fileURL.standardizedFileURL
        let failureAddress = errorAddress ?? realmAddress ?? resolvedURL
        let target: (replacement: UUID?, select: Bool)
        if let download {
            guard let downloadTarget = packageDownloadTarget(download) else { return nil }
            target = downloadTarget
        } else {
            target = (replacingTabId, true)
        }
        let replacingTabId = target.replacement
        guard FileManager.default.fileExists(atPath: resolvedURL.path) else {
            logger.error(" Not found .actr Documents:\(resolvedURL.path)")
            if reportFailure {
                showPackageImportFailure(.packageNotFound, at: failureAddress, replacingTabId: replacingTabId, download: download)
            }
            return nil
        }

        // Check if it's a directory (dev mode) or archive
        var isDirectory: ObjCBool = false
        FileManager.default.fileExists(atPath: resolvedURL.path, isDirectory: &isDirectory)

        let rootDir: URL
        var packageDigest: String?
        var cachedArchiveURL: URL?

        if isDirectory.boolValue {
            // Directory mode - use directly
            rootDir = resolvedURL
        } else {
            // Package archive mode — digest-addressed cache (15-B B2, 05 §15):
            // archive kept at cache/packages/sha256/<digest>/package.actr,
            // extraction at cache/extracted/sha256/<digest>/ (reused on reopen).
            do {
                let digest = try knownDigest ?? ActrPackageDownloadService.sha256FileSync(at: resolvedURL)
                let archiveURL = try ActrPackageCache.installArchive(at: resolvedURL, digest: digest)
                rootDir = try ActrPackageCache.extractArchiveIfNeeded(archiveURL, digest: digest) {
                    try self.validateExtractedPackage(
                        at: $0,
                        requireSignature: requireSignature,
                        additionalTrustedKeys: additionalTrustedKeys
                    )
                }
                packageDigest = digest
                cachedArchiveURL = archiveURL
            } catch {
                logger.error(" .actr Loading failed:\(error.localizedDescription)")
                if reportFailure {
                    showPackageImportFailure(.init(error, fallback: .invalidPackage), at: failureAddress,
                                             replacingTabId: replacingTabId, download: download)
                }
                return nil
            }
        }

        do {
            let manifestInfo = try readPackageManifest(
                fromRoot: rootDir,
                requireSignature: !isDirectory.boolValue && requireSignature,
                additionalTrustedKeys: additionalTrustedKeys
            )
            let tabTitle = manifestInfo.name ?? resolvedURL.deletingPathExtension().lastPathComponent

            // Register as downloaded app if appId is provided.
            if let appId = manifestInfo.appId {
                registerApp(
                    name: tabTitle,
                    bundleId: appId,
                    version: manifestInfo.version,
                    description: manifestInfo.description,
                    sourceType: .downloaded,
                    sourcePath: resolvedURL.path,
                    icon: manifestInfo.icon
                )
            }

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
                let newTab = appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    unifiedScript: unified,
                    // 15-B B4: for package archives, hand the renderer the
                    // digest-addressed extraction dir + entry so it can read the
                    // verified bytes directly.
                    guestExtractedPath: isDirectory.boolValue ? nil : rootDir.path,
                    guestEntry: isDirectory.boolValue ? nil : manifestInfo.unifiedScript,
                    contractName: manifestInfo.contractName,
                    contractVersion: manifestInfo.contractVersion,
                    permissions: manifestInfo.permissions,
                    capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                    localStorageOrigin: manifestInfo.storageOrigin(
                        devDirectory: isDirectory.boolValue ? resolvedURL : nil,
                        applicationTemplateId: storageApplicationTemplateId
                    ),
                    localStoragePublisherIdentity: publisherStorageIdentity,
                    preparedLocalStorage: preparedLocalStorage,
                    leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                    rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible,
                    themeColor: manifestInfo.themeColor,
                    // Realm navigation and instance creation record the final address.
                    recordHistoryVisit: realmAddress == nil && isDirectory.boolValue,
                    replacingTabId: replacingTabId,
                    selectTab: target.select,
                    realmAddress: realmAddress,
                    verifiedAppName: manifestInfo.name
                )
                // 15-B B6: after rendering a package archive, offer instance
                // creation (confirm page → serviceCreate → URI replace).
                if presentInstanceCreation, !isDirectory.boolValue,
                   let packageDigest, let cachedArchiveURL {
                    offerInstanceCreation(
                        for: newTab,
                        packageTitle: tabTitle,
                        packagePath: cachedArchiveURL.path,
                        packageDigest: packageDigest,
                        displayName: manifestInfo.name,
                        permissions: manifestInfo.permissions
                    )
                }
                schedulePackageCacheEviction()
                return newTab
            }
            // Legacy: Double Engine Structure
            else if leftPanelScript != nil || rightPanelScript != nil {
                logger.debug("🔄 [BrowserViewModel] Use Legacy Double Engine Structure")
                let newTab = appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    leftPanelScript: leftPanelScript,
                    rightPanelScript: rightPanelScript,
                    guestExtractedPath: isDirectory.boolValue ? nil : rootDir.path,
                    contractName: manifestInfo.contractName,
                    contractVersion: manifestInfo.contractVersion,
                    permissions: manifestInfo.permissions,
                    capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                    leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                    rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible,
                    themeColor: manifestInfo.themeColor,
                    recordHistoryVisit: realmAddress == nil,
                    replacingTabId: replacingTabId,
                    selectTab: target.select,
                    realmAddress: realmAddress,
                    verifiedAppName: manifestInfo.name
                )
                schedulePackageCacheEviction()
                return newTab
            } else if let script = guestScript {
                // Old architecture: one compatible guest.js
                logger.debug("🔄 [BrowserViewModel] Use compatible mode (guestScript)")
                let newTab = appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    guestScript: script,
                    guestExtractedPath: isDirectory.boolValue ? nil : rootDir.path,
                    contractName: manifestInfo.contractName,
                    contractVersion: manifestInfo.contractVersion,
                    permissions: manifestInfo.permissions,
                    capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                    themeColor: manifestInfo.themeColor,
                    recordHistoryVisit: realmAddress == nil,
                    replacingTabId: replacingTabId,
                    selectTab: target.select,
                    realmAddress: realmAddress,
                    verifiedAppName: manifestInfo.name
                )
                schedulePackageCacheEviction()
                return newTab
            } else {
                if realmAddress != nil { throw ActrOpenFailure.invalidPackage }
                // No script, display application information page
                let html = renderACTRInfoHTML(
                    name: manifestInfo.name ?? "Unknown App",
                    version: manifestInfo.version ?? "0.0.0",
                    description: manifestInfo.description ?? "No description provided.",
                    sourcePath: resolvedURL.path
                )
                let newTab = appendRuntimeTab(
                    title: tabTitle,
                    sourceURL: resolvedURL,
                    appId: manifestInfo.appId,
                    htmlContent: html,
                    guestExtractedPath: isDirectory.boolValue ? nil : rootDir.path,
                    replacingTabId: replacingTabId,
                    selectTab: target.select,
                    verifiedAppName: manifestInfo.name
                )
                schedulePackageCacheEviction()
                return newTab
            }
        } catch {
            logger.error("ACTR package could not be loaded: \(error)")
            if reportFailure {
                showPackageImportFailure(.init(error, fallback: .invalidPackage), at: failureAddress,
                                         replacingTabId: replacingTabId, download: download)
            }
            return nil
        }
    }

    private func showPackageImportFailure(
        _ failure: ActrOpenFailure,
        at source: URL,
        replacingTabId: UUID?,
        download: PendingPackageDownload?
    ) {
        let tabId: UUID
        if let download {
            guard let target = packageDownloadTarget(download) else { return }
            tabId = target.replacement ?? addNewTab(focusAddressBar: false, select: target.select).id
        } else if let replacingTabId {
            tabId = replacingTabId
        } else {
            tabId = addNewTab(focusAddressBar: false).id
        }
        guard let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
        showActrOpenFailure(failure, at: index, address: download?.url ?? source)
    }

    // MARK: - Restart Restore (15-B B7)
    // Session tabs (http/https + actr:// instance + actro:// package) are
    // persisted by BrowserDataRepository.saveSession; on launch the session is
    // rebuilt, actr:// addresses rebind via serviceRecover with the same ActrId.

    private var didRestoreSession = false
    private var restoringSession = false

    /// One-shot launch restore; called from AppDelegate after startup.
    func restoreSessionIfNeeded(
        loadSession: @MainActor () -> BrowserDataRepository.RestoredSession? = {
            BrowserDataRepository.shared.restoreSession()
        }
    ) {
        guard !didRestoreSession else { return }
        didRestoreSession = true
        guard let session = loadSession(), !session.tabs.isEmpty else { return }
        logger.notice("🔄 [RestoreSession] restoring \(session.tabs.count) session tab(s)")
        restoringSession = true

        // The persisted session is the source of truth on launch: drop the
        // placeholder Start Page created in init() so restoring does not leave
        // an extra blank tab next to the restored ones, but restore it if no
        // saved tab could be rebuilt so launch never lands on an empty overview.
        let placeholderStartTab: Tab?
        if tabs.count == 1, let only = tabs.first,
           only.systemTabType == .startPage, only.url == nil {
            placeholderStartTab = only
            tabs.removeAll()
            tabSlotPositions.removeAll()
            currentTabId = nil
        } else {
            placeholderStartTab = nil
        }

        let restored = session.tabs.map(restoreSavedTab)
        let activeTab = restored.indices.contains(session.activeTabIndex) ? restored[session.activeTabIndex] : nil
        if let activeTabId = activeTab ?? restored.compactMap({ $0 }).last {
            currentTabId = activeTabId
            actriumMode = .focus(tabId: activeTabId)
        } else if tabs.isEmpty {
            let startTab = placeholderStartTab ?? Tab(
                title: "Start Page",
                systemTabType: .startPage,
                backgroundColor: AppColors.nativeTabBackgroundHex
            )
            tabs.append(startTab)
            tabSlotPositions[startTab.id] = 0
            currentTabId = startTab.id
            actriumMode = .focus(tabId: startTab.id)
        }
        restoringSession = false
        if restored.contains(where: { $0 != nil }) {
            persistBrowserPageSession()
        }
        objectWillChange.send()
    }

    private func restoreSavedTab(_ saved: BrowserDataRepository.RestoredSessionTab) -> UUID? {
        guard let url = URL(string: saved.address) else { return nil }
        switch url.scheme?.lowercased() {
        case "http", "https":
            let tab = Tab(title: saved.title, url: url)
            tabs.append(tab)
            tabSlotPositions[tab.id] = tabs.count - 1
            return tab.id
        case "actr":
            return restoreSavedRealm(saved, address: url)
        case let scheme where ActriumAppURLScheme.isSupported(scheme):
            return restoreSavedPackage(saved, address: url)
        default:
            return nil
        }
    }

    private func appendSavedAppTab(_ saved: BrowserDataRepository.RestoredSessionTab, address: URL) -> Int {
        tabs.append(Tab(title: saved.title, id: saved.id, url: address))
        let index = tabs.count - 1
        tabSlotPositions[saved.id] = index
        return index
    }

    private func restoreSavedRealm(_ saved: BrowserDataRepository.RestoredSessionTab, address: URL) -> UUID? {
        guard let sanitized = ActrLinkInvite.strippingInviteArgs(from: address.absoluteString),
              let url = URL(string: sanitized),
              let link = try? ActriumCore.parseActrUri(
                  uri: sanitized, installationId: InstallationIdProvider.getOrCreate()
              ), let realm = link.realmId,
              link.isLocal || redeemedRealms.contains("\(realm)@\(link.domain)") else { return nil }
        let index = appendSavedAppTab(saved, address: url)
        if link.isLocal {
            restoreInstanceTab(address: url, title: saved.title, tabIndex: index)
        } else {
            deferredRealmLinks[saved.id] = link
        }
        return saved.id
    }

    private func restoreSavedPackage(_ saved: BrowserDataRepository.RestoredSessionTab, address: URL) -> UUID {
        let index = appendSavedAppTab(saved, address: address)
        if let path = appSourcePath(for: address) {
            importACTRPackage(
                from: URL(fileURLWithPath: path),
                presentInstanceCreation: false,
                replacingTabId: saved.id,
                errorAddress: address
            )
            tabs[index].url = address
            tabs[index].title = saved.title
        } else {
            showActrOpenFailure(.packageNotFound, at: index, address: address, title: saved.title)
        }
        return saved.id
    }

    /// Resolve a registered bundle ID or use the path carried by the package URL.
    private func appSourcePath(for url: URL) -> String? {
        if let bundleId = ActriumAppURLScheme.bundleId(from: url) {
            return appRepository.getByBundleId(bundleId)?.sourcePath
        }
        return url.path
    }

    /// Recovers one actr:// instance tab: serviceRecover (same ActrId) →
    /// re-render from the digest cache → restore the instance address.
    private func restoreInstanceTab(
        address: URL, title: String, tabIndex: Int, recordRealmVisit: Bool = false
    ) {
        guard let actrId = serviceInstanceStore.resolveActrId(byAddressLabel: address.lastPathComponent),
              let expectedDigest = serviceInstanceStore.knownDigest(actrId: actrId)
        else {
            logger.error("Instance record missing for \(address.absoluteString) (SERVICE_NOT_FOUND)")
            showActrOpenFailure(.instanceNotFound, at: tabIndex, address: address, title: title)
            return
        }
        let tabId = tabs[tabIndex].id
        cancelRealmRefresh(tabId)
        let restoreId = UUID()
        if !startActrOpenRetry(restoreId, tabId: tabId, address: address) {
            unloadRealmFront(at: tabIndex)
            tabs[tabIndex].url = address
            tabs[tabIndex].title = title
        }
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            defer {
                finishActrOpenRetry(restoreId, tabId: tabId)
                if realmRefreshes[tabId]?.id == restoreId { realmRefreshes.removeValue(forKey: tabId) }
            }
            let recovery: Result<ActrServiceHandle, Error>
            do {
                recovery = .success(try await serviceInstanceStore.serviceRecover(
                    actrId: actrId,
                    expectedPackageDigest: expectedDigest
                ))
            } catch {
                recovery = .failure(error)
            }
            guard !Task.isCancelled, let refresh = realmRefreshes[tabId], refresh.id == restoreId,
                  let index = tabs.firstIndex(where: { $0.id == tabId }) else { return }
            switch recovery {
            case .success(let handle):
                let loaded = importACTRPackage(
                    from: ActrPackageCache.archiveURL(forDigest: handle.packageDigest),
                    knownDigest: handle.packageDigest,
                    presentInstanceCreation: false,
                    replacingTabId: tabId,
                    realmAddress: address
                )
                tabs[index].title = title
                if loaded != nil { recordVisit(tabs[index], when: refresh.localInstance?.recordVisit == true) }
                persistBrowserPageSession()
            case .failure(let error):
                logger.error("Could not recover local instance \(actrId): \(error)")
                showActrOpenFailure(.init(error), at: index, address: address, title: title)
            }
        }
        realmRefreshes[tabId] = (restoreId, task, nil, LocalInstanceRecovery(address: address, recordVisit: recordRealmVisit))
        persistBrowserPageSession()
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

            // Register as local dev app if appId is provided.
            if let appId = manifestInfo.appId {
                registerApp(
                    name: tabTitle,
                    bundleId: appId,
                    version: manifestInfo.version,
                    description: manifestInfo.description,
                    sourceType: .localDev,
                    sourcePath: directoryURL.path,
                    icon: manifestInfo.icon
                )
            }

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
                // System app type takes priority (no scripts needed)
                if let systemType = manifestInfo.systemAppType {
                    logger.notice(" [loadFromDevDirectory] System Applications: \(tabTitle) (type: \(systemType.rawValue))")
                    self?.appendSystemTab(
                        title: tabTitle,
                        systemType: systemType,
                        leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                        rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible
                    )
                } else if let unified = unifiedScript {
                    self?.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: directoryURL,
                        appId: manifestInfo.appId,
                        unifiedScript: unified,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions,
                        capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                        localStorageOrigin: manifestInfo.storageOrigin(devDirectory: directoryURL),
                        leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                        rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible,
                        themeColor: manifestInfo.themeColor,
                        verifiedAppName: tabTitle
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
                        capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                        leftPanelDefaultVisible: manifestInfo.leftPanelDefaultVisible,
                        rightPanelDefaultVisible: manifestInfo.rightPanelDefaultVisible,
                        themeColor: manifestInfo.themeColor,
                        verifiedAppName: tabTitle
                    )
                } else if let script = guestScript {
                    self?.appendRuntimeTab(
                        title: tabTitle,
                        sourceURL: directoryURL,
                        appId: manifestInfo.appId,
                        guestScript: script,
                        contractName: manifestInfo.contractName,
                        contractVersion: manifestInfo.contractVersion,
                        permissions: manifestInfo.permissions,
                        capabilityManifestJSON: manifestInfo.capabilityManifestJSON,
                        themeColor: manifestInfo.themeColor,
                        verifiedAppName: tabTitle
                    )
                } else {
                    logger.warning(" [loadFromDevDirectory] No script file found")
                }
            }
        } catch {
            logger.error(" Development directory load failed:\(error.localizedDescription)")
        }
    }

    /// Register an Actrium app in the database
    /// This allows the app to be opened via actro://bundleId URL
    private func registerApp(
        name: String,
        bundleId: String,
        version: String?,
        description: String?,
        sourceType: AppSourceType,
        sourcePath: String,
        icon: String?
    ) {
        // Check if already registered
        if let existing = appRepository.getByBundleId(bundleId) {
            // Update existing entry
            var updated = existing
            updated.sourcePath = sourcePath
            if let v = version { updated.version = v }
            if let d = description { updated.description = d }
            if let i = icon { updated.icon = i }
            appRepository.update(updated)
            logger.notice("📱 [registerApp] Update application: \(bundleId)")
        } else {
            // Create new entry
            let app = InstalledActriumApp(
                name: name,
                bundleId: bundleId,
                version: version,
                description: description,
                sourceType: sourceType,
                sourcePath: sourcePath,
                icon: icon
            )
            appRepository.add(app)
            logger.notice("📱 [registerApp] Register new applications: \(bundleId) -> \(sourcePath)")
        }
    }

    /// Append a system tab (debug, history, bookmarks)
    private func appendSystemTab(
        title: String,
        systemType: SystemTabType,
        leftPanelDefaultVisible: Bool = false,
        rightPanelDefaultVisible: Bool = false
    ) {
        let newTab = Tab(
            title: title,
            systemTabType: systemType,
            leftPanelDefaultVisible: leftPanelDefaultVisible,
            rightPanelDefaultVisible: rightPanelDefaultVisible
        )
        tabs.append(newTab)
        tabSlotPositions[newTab.id] = tabs.count - 1
        leftPanelVisibility[newTab.id] = leftPanelDefaultVisible
        logger.notice(" Loaded system applications:\(title)")
        persistBrowserPageSession()
    }

    @discardableResult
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
        localStorageOrigin: String? = nil,
        localStoragePublisherIdentity: String? = nil,
        preparedLocalStorage: PreparedLocalStorage? = nil,
        leftPanelDefaultVisible: Bool = true,
        rightPanelDefaultVisible: Bool = false,
        themeColor: String? = nil,
        recordHistoryVisit: Bool = true,
        replacingTabId: UUID? = nil,
        selectTab: Bool = true,
        realmAddress: URL? = nil,
        verifiedAppName: String? = nil
    ) -> Tab {
        // Use actro:// URL for History and address bar
        let appURL = realmAddress ?? ActriumAppURLScheme.appURL(filePath: sourceURL.path) ?? sourceURL

        // Same-tab replace (actr:// discovery funnel, 15-B B6): update the
        // originating tab in place so the address bar replaces instead of a
        // second tab appearing. Falls through to append when the tab is gone.
        if let replacingTabId,
           let index = tabs.firstIndex(where: { $0.id == replacingTabId }) {
            tabs[index].title = title
            tabs[index].url = appURL
            tabs[index].appId = appId
            tabs[index].legacyActrBridge = ActriumApp.isLegacyActrBridgePackage(sourceURL)
            tabs[index].htmlContent = htmlContent
            tabs[index].systemTabType = nil
            tabs[index].actrOpenFailure = nil
            tabs[index].actrOpenRetryId = nil
            tabs[index].guestScript = guestScript
            tabs[index].leftPanelScript = leftPanelScript
            tabs[index].rightPanelScript = rightPanelScript
            tabs[index].unifiedScript = unifiedScript
            tabs[index].guestExtractedPath = guestExtractedPath
            tabs[index].guestEntry = guestEntry
            tabs[index].contractName = contractName
            tabs[index].contractVersion = contractVersion
            tabs[index].verifiedAppName = verifiedAppName
            tabs[index].permissions = permissions
            tabs[index].capabilityManifestJSON = capabilityManifestJSON
            tabs[index].localStorageOrigin = localStorageOrigin
            tabs[index].localStoragePublisherIdentity = localStoragePublisherIdentity
            tabs[index].preparedLocalStorage = preparedLocalStorage
            tabs[index].leftPanelDefaultVisible = leftPanelDefaultVisible
            tabs[index].rightPanelDefaultVisible = rightPanelDefaultVisible
            if let themeColor { tabs[index].backgroundColor = themeColor }
            leftPanelVisibility[tabs[index].id] = leftPanelDefaultVisible
            // Force the renderer to pick up the replaced content.
            tabs[index].reloadNonce &+= 1
            if realmAddress == nil, selectTab { currentTabId = tabs[index].id }

            logger.notice(" Loaded .actr (replaced tab): \(title)")
            if recordHistoryVisit {
                recordVisit(tabs[index])
            }
            objectWillChange.send()
            persistBrowserPageSession()
            return tabs[index]
        }

        let newTab = Tab(
            title: title,
            url: appURL,
            appId: appId,
            legacyActrBridge: ActriumApp.isLegacyActrBridgePackage(sourceURL),
            htmlContent: htmlContent,
            guestScript: guestScript,
            leftPanelScript: leftPanelScript,
            rightPanelScript: rightPanelScript,
            unifiedScript: unifiedScript,
            guestExtractedPath: guestExtractedPath,
            guestEntry: guestEntry,
            capabilityManifestJSON: capabilityManifestJSON,
            localStorageOrigin: localStorageOrigin,
            localStoragePublisherIdentity: localStoragePublisherIdentity,
            preparedLocalStorage: preparedLocalStorage,
            contractName: contractName,
            contractVersion: contractVersion,
            permissions: permissions,
            leftPanelDefaultVisible: leftPanelDefaultVisible,
            rightPanelDefaultVisible: rightPanelDefaultVisible,
            backgroundColor: themeColor,
            verifiedAppName: verifiedAppName
        )
        logger.debug("📝 [appendRuntimeTab] Create New Tab: \(title), ID=\(newTab.id.uuidString.prefix(8)), bg=\(newTab.backgroundColor)")
        tabs.append(newTab)
        if selectTab {
            currentTabId = newTab.id
            if actriumMode.isInFocusMode { actriumMode = .focus(tabId: newTab.id) }
        }
        tabSlotPositions[newTab.id] = tabs.count - 1
        leftPanelVisibility[newTab.id] = leftPanelDefaultVisible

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

        // Realm opens and instance creation record their final addresses
        // after navigation succeeds.
        if recordHistoryVisit {
            recordVisit(newTab)
        }
        persistBrowserPageSession()
        return newTab
    }

    private func recordVisit(_ tab: Tab, when shouldRecord: Bool = true) {
        guard shouldRecord else { return }
        if let historyVisitRecorder {
            historyVisitRecorder(tab)
        } else {
            historyVM?.recordVisit(tab: tab)
        }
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

    /// Escapes text interpolated into the static HTML error/info pages.
    private func escapeHTML(_ text: String) -> String {
        text
            .replacingOccurrences(of: "&", with: "&amp;")
            .replacingOccurrences(of: "<", with: "&lt;")
            .replacingOccurrences(of: ">", with: "&gt;")
            .replacingOccurrences(of: "\"", with: "&quot;")
            .replacingOccurrences(of: "'", with: "&#39;")
    }

    /// Validates a staging extraction before it enters the digest cache
    /// (05 §15): manifest signature (actr-package/2) plus per-file SHA-256
    /// integrity. Throws on failure so the cache never keeps unverified bytes.
    private func validateExtractedPackage(
        at root: URL,
        requireSignature: Bool = true,
        additionalTrustedKeys: [Data] = []
    ) throws {
        _ = try readPackageManifest(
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
                <h1>🧩 \(escapeHTML(name))</h1>
                <div class="meta">
                    <span class="pill">version \(escapeHTML(version))</span>
                    <span class="pill">ACTR package</span>
                </div>
                <div class="desc">\(escapeHTML(description))</div>
                <div class="path">\(escapeHTML(sourcePath))</div>
            </div>
        </body>
        </html>
        """
    }
}
extension BrowserViewModel: TabWindowTransferOwner {
    func hasPendingLocalInstanceVisit(for id: UUID) -> Bool {
        realmRefreshes[id]?.localInstance?.recordVisit == true
    }
}
