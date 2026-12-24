import SwiftUI
import UIKit
import React
import React_RCTAppDelegate

private let logger = AppLogger.reactNative

struct SingleTabRootIdentity: Hashable {
    let tabId: UUID
    let windowId: UUID
    let runtimeFingerprint: String
    let rebuildGeneration: Int
    /// Distinguishes the content the native root shows. A tab that turns into a
    /// different tab-backed `about:` page (`about:history` → `about:bookmarks`)
    /// keeps its id, so without this SwiftUI would keep the old surface and
    /// only update props.
    let contentVariant: String
}

/// Single Tab RootView - Every one. Tab Independent React Native RootView
/// One. Bridge + Multiple RootView Structure
struct SingleTabRootView: View {
    let tab: Tab
    @ObservedObject var viewModel: BrowserViewModel
    @ObservedObject private var runtimePool = RuntimeInstancePool.shared
    var historyVM: HistoryViewModel?
    let containerSize: CGSize
    var safeAreaInsets: RuntimeSafeAreaInsets = .zero

    /// Always resolve the latest tab snapshot from `viewModel.tabs` when the
    /// tab lives in the browser list, falling back to the passed-in value for
    /// standalone system tabs (`systemTabs`). This prevents a parent
    /// `GeometryReader` closure from pinning a stale `Tab` copy after an
    /// in-place Realm Front replacement.
    private var resolvedTab: Tab {
        viewModel.tabs.first(where: { $0.id == tab.id }) ?? tab
    }

    var body: some View {
        let activeTab = resolvedTab
        Group {
            if activeTab.isWebPage {
                // Ordinary http/https pages render in WKWebView. The identity is
                // fixed per tab id so URL/title updates never recreate the view;
                // it also stays clear of the RN pool's fingerprint space.
                WebTabRepresentable(
                    tab: activeTab,
                    viewModel: viewModel,
                    historyVM: historyVM,
                    containerSize: containerSize
                )
                .id(SingleTabRootIdentity(
                    tabId: activeTab.id,
                    windowId: viewModel.windowId,
                    runtimeFingerprint: "web.\(activeTab.id.uuidString)",
                    rebuildGeneration: 0,
                    contentVariant: "web"
                ))
            } else {
                let fingerprint = RuntimeInstancePool.canonicalFingerprint(activeTab.runtimeFingerprint)
                let identity = SingleTabRootIdentity(
                    tabId: activeTab.id,
                    windowId: viewModel.windowId,
                    runtimeFingerprint: fingerprint,
                    rebuildGeneration: runtimePool.rebuildGeneration(for: fingerprint),
                    contentVariant: activeTab.systemTabType?.rawValue ?? "guest"
                )
                SingleTabRootRepresentable(
                    tab: activeTab,
                    viewModel: viewModel,
                    historyVM: historyVM,
                    containerSize: containerSize,
                    safeAreaInsets: safeAreaInsets,
                    identity: identity
                )
            }
        }
        // The cached React root outlives this SwiftUI view. Push the native
        // foreground transition so a running Guest speech session stops when
        // the user switches tabs or leaves fullscreen. Skip the disappear
        // notification when this view was torn down solely because the tab
        // swapped to a new runtime fingerprint in place.
        .onAppear { updateForeground(true) }
        .onDisappear {
            if resolvedTab.runtimeFingerprint == tab.runtimeFingerprint {
                updateForeground(false)
            }
        }
    }

    private func updateForeground(_ isForeground: Bool) {
        let activeTab = resolvedTab
        guard !activeTab.isWebPage else { return }
        ActriumReactNativeHost.shared.updateTabForeground(
            tabId: activeTab.id,
            windowId: viewModel.windowId,
            isForeground: isForeground
        )
    }
}

private final class SingleTabContainerView: UIView {
    private var lastLayoutSize: CGSize = .zero

    override func layoutSubviews() {
        super.layoutSubviews()
        guard bounds.width > 0, bounds.height > 0 else { return }
        let sizeChanged = lastLayoutSize != bounds.size
        lastLayoutSize = bounds.size
        for subview in subviews {
            if subview.frame != bounds {
                subview.frame = bounds
            }
            #if canImport(React)
            if sizeChanged,
               let rootView = subview as? RCTRootView,
               let uiManager = (rootView.bridge as RCTBridge?)?.uiManager {
                uiManager.setSize(bounds.size, for: rootView)
            }
            #endif
        }
    }
}

struct SingleTabRootRepresentable: UIViewRepresentable {
    let tab: Tab
    @ObservedObject var viewModel: BrowserViewModel
    var historyVM: HistoryViewModel?
    let containerSize: CGSize
    var safeAreaInsets: RuntimeSafeAreaInsets = .zero
    let identity: SingleTabRootIdentity

    func makeCoordinator() -> Coordinator {
        Coordinator(
            tab: tab,
            viewModel: viewModel,
            safeAreaInsets: safeAreaInsets,
            identity: identity
        )
    }

    func makeUIView(context: Context) -> UIView {
        #if canImport(React)
        let container = SingleTabContainerView()
        container.backgroundColor = .clear
        container.clipsToBounds = true
        if containerSize.width > 0 && containerSize.height > 0 {
            container.frame = CGRect(origin: .zero, size: containerSize)
        }
        mountRootView(in: container, coordinator: context.coordinator)
        return container
        #else
        return UIView()
        #endif
    }

    #if canImport(React)
    private func mountRootView(in container: UIView, coordinator: Coordinator) {
        logger.notice("[SingleTabRootView] Getting RootView for Tab: \(tab.title) (\(tab.id.uuidString.prefix(8)))")

        let existingView = ActriumReactNativeHost.shared.cachedViewForTab(
            tabId: tab.id,
            windowId: viewModel.windowId
        )
        let initialProperties = makeProperties(includeScrollOffsets: true)
        let rootView = ActriumReactNativeHost.shared.viewForTab(
            tabId: tab.id,
            windowId: viewModel.windowId,
            fingerprint: tab.runtimeFingerprint,
            initialProperties: initialProperties
        )
        let reusedCachedRoot = (existingView != nil && existingView === rootView)

        for subview in container.subviews where subview !== rootView {
            subview.removeFromSuperview()
        }

        rootView.translatesAutoresizingMaskIntoConstraints = true
        rootView.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        rootView.backgroundColor = .clear

        let targetSize = containerSize.width > 0 && containerSize.height > 0 ? containerSize : container.bounds.size
        if targetSize.width > 0 && targetSize.height > 0 {
            let frame = CGRect(origin: .zero, size: targetSize)
            rootView.frame = frame
            rootView.bounds = frame
        }

        if rootView.superview !== container {
            rootView.removeFromSuperview()
            container.addSubview(rootView)
        }

        if let rctRootView = rootView as? RCTRootView {
            coordinator.rootView = rctRootView
            if reusedCachedRoot {
                // `RuntimeInstance.loadContent` returns an existing cached root view
                // without applying `initialProperties`. Push fresh props when remounting
                // a cached root so tab re-entry and same-fingerprint content swaps pick up
                // data and reloadNonce updates made while the tab was off screen.
                rctRootView.appProperties = makeProperties(includeScrollOffsets: false)
            }
            rctRootView.sizeFlexibility = .none
            if targetSize.width > 0 && targetSize.height > 0 {
                setupRootViewOnce(rctRootView, frame: CGRect(origin: .zero, size: targetSize))
                if let uiManager = (rctRootView.bridge as RCTBridge?)?.uiManager {
                    uiManager.setSize(targetSize, for: rctRootView)
                }
            }
        }
        container.setNeedsLayout()
        coordinator.lastIdentity = identity
        coordinator.lastLeftPanelVisible = viewModel.isLeftPanelVisible(for: tab.id)
        coordinator.lastReloadKey = tab.reloadNonce
        coordinator.lastCapabilityRevision = tab.capabilityRevision
        coordinator.lastSafeAreaInsets = safeAreaInsets
        coordinator.lastGuestContentKey = Self.guestContentKey(for: tab)
        if targetSize.width > 0 && targetSize.height > 0 {
            coordinator.lastUpdatedSize = targetSize
            coordinator.lastPropsSize = targetSize
        }
    }
    #endif

    func updateUIView(_ uiView: UIView, context: Context) {
        #if canImport(React)
        let coordinator = context.coordinator
        if coordinator.lastIdentity != identity
            || coordinator.rootView == nil
            || coordinator.rootView?.superview !== uiView {
            mountRootView(in: uiView, coordinator: coordinator)
            return
        }

        guard let rootView = coordinator.rootView else { return }
        guard containerSize.width > 0 && containerSize.height > 0 else { return }

        let newFrame = CGRect(origin: .zero, size: containerSize)

        // Inspection isLeftPanelVisible Change (update immediately, no waiting) debounce)
        let currentIsLeftPanelVisible = viewModel.isLeftPanelVisible(for: tab.id)
        let currentGuestContentKey = Self.guestContentKey(for: tab)
        let sizeChanged = coordinator.lastUpdatedSize != containerSize
        let reloadKeyChanged = coordinator.lastReloadKey != tab.reloadNonce
        let capabilityRevisionChanged = coordinator.lastCapabilityRevision != tab.capabilityRevision
        let leftPanelChanged = coordinator.lastLeftPanelVisible != currentIsLeftPanelVisible
        let safeAreaInsetsChanged = coordinator.lastSafeAreaInsets != safeAreaInsets
        let guestContentChanged = coordinator.lastGuestContentKey != currentGuestContentKey

        // 🛑 Guard: Skip if there is no change in key attributes — Prevention SwiftUI ↔ RN Feedback cycle
        if !leftPanelChanged && !reloadKeyChanged && !capabilityRevisionChanged && !safeAreaInsetsChanged && !guestContentChanged && !sizeChanged && coordinator.lastPropsSize == containerSize {
            return
        }

        if leftPanelChanged || reloadKeyChanged || capabilityRevisionChanged || safeAreaInsetsChanged || guestContentChanged {
            coordinator.lastLeftPanelVisible = currentIsLeftPanelVisible
            coordinator.lastReloadKey = tab.reloadNonce
            coordinator.lastCapabilityRevision = tab.capabilityRevision
            coordinator.lastSafeAreaInsets = safeAreaInsets
            coordinator.lastGuestContentKey = currentGuestContentKey
            rootView.appProperties = self.makeProperties()
            logger.debug("[SingleTabRootView] Key attribute change, update immediately props (tab: \(tab.title))")
        }

        // First set-up: ensure layer And discipline the right configuration
        if coordinator.lastUpdatedSize == .zero {
            setupRootViewOnce(rootView, frame: newFrame)
        }

        // Native frame Update only when size changes
        if sizeChanged {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            rootView.frame = newFrame
            rootView.bounds = newFrame
            CATransaction.commit()
        }

        // Draging: Update only Yoga Layout (Performance)60fps No, no, no, no, no. React re-render
        coordinator.throttledYogaUpdate(newSize: containerSize) { [weak rootView] throttledSize in
            guard let rootView = rootView else { return }

            if let uiManager = (rootView.bridge as RCTBridge?)?.uiManager {
                uiManager.setSize(throttledSize, for: rootView)
            }

            rootView.setNeedsLayout()
            rootView.layoutIfNeeded()
        }

        // End of drag: Delay synchronisation after size changes React props
        if sizeChanged {
            coordinator.scheduleDragEndUpdate { [weak rootView, weak coordinator] in
                guard let rootView = rootView, let coordinator = coordinator else { return }

                if coordinator.lastPropsSize != containerSize {
                    coordinator.lastPropsSize = containerSize
                    rootView.appProperties = self.makeProperties()
                    logger.debug("[SingleTabRootView] Drag over. Sync the new dimensions to props: \(containerSize) (tab: \(tab.title))")
                }
            }
        }
        #endif
    }

    /// First setup RootView It's... layer and constraints (exercise only once)
    private func setupRootViewOnce(_ rootView: RCTRootView, frame: CGRect) {
        // Settings masksToBounds Prevention RN Spill
        rootView.clipsToBounds = true
        rootView.sizeFlexibility = .none

        rootView.frame = frame
        rootView.bounds = frame

        // Keep contentView tracking rootView bounds without duplicating Auto Layout constraints
        let contentView = rootView.contentView
        contentView.translatesAutoresizingMaskIntoConstraints = true
        contentView.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        contentView.frame = rootView.bounds
        contentView.clipsToBounds = true
    }

    private func makeProperties(includeScrollOffsets: Bool = false) -> [String: Any] {
        let runtimeProperties = tab.runtimeSingleRootProperties(
            isLeftPanelVisible: viewModel.isLeftPanelVisible(for: tab.id),
            containerHeight: runtimeDimension(containerSize.height),
            containerWidth: runtimeDimension(containerSize.width),
            safeAreaInsets: safeAreaInsets
        )

        var tabDict = runtimeProperties.tab
        tabDict[RuntimeBridgeContract.windowId] = viewModel.windowId.uuidString
        tabDict[RuntimeBridgeContract.status] = tab.status.rawValue
        if includeScrollOffsets && !tab.scrollOffsets.isEmpty {
            tabDict[RuntimeBridgeContract.scrollOffsets] = tab.scrollOffsets.mapValues { offset in
                ["x": offset.x, "y": offset.y]
            }
        }

        // Add icon and appUrl if available
        if let icon = tab.icon {
            tabDict[RuntimeBridgeContract.icon] = icon
        }

        // System app tabs (History/Bookmarks)
        if let systemType = tab.systemTabType {
            tabDict[RuntimeBridgeContract.systemAppType] = systemType.rawValue

            switch systemType {
            case .history:
                tabDict.merge(
                    LibraryTabData.configuration(
                        for: .history,
                        history: historyVM?.allItems ?? [],
                        bookmarks: [],
                        historyPage: tab.historyPageIndex
                    )
                ) { _, new in new }
                if let historyVM = historyVM {
                    tabDict["historyGroups"] = historyVM.closedGroups.map { group in
                        [
                            "id": group.id.uuidString,
                            "name": group.name,
                            "color": group.color.rawValue,
                            "tabs": group.tabs.map { tab in
                                var tabDict: [String: Any] = ["title": tab.title]
                                if let url = tab.appURL {
                                    tabDict["appURL"] = url.absoluteString
                                }
                                return tabDict
                            },
                            "closedAt": group.closedAt.timeIntervalSince1970 * 1000
                        ] as [String: Any]
                    }
                }
            case .bookmarks:
                tabDict.merge(
                    LibraryTabData.configuration(
                        for: .bookmarks,
                        history: [],
                        bookmarks: viewModel.bookmarks
                    )
                ) { _, new in new }
            case .login, .settings, .globalSearch, .actrDiscovery:
                break
            }
        } else {
            // Regular ACTR tabs
            if let url = tab.url {
                tabDict[RuntimeBridgeContract.appUrl] = url.absoluteString
            }
            if let htmlContent = tab.htmlContent {
                tabDict[RuntimeTabPropsContract.htmlContent] = htmlContent
            }
            if let contractName = tab.contractName, let contractVersion = tab.contractVersion {
                tabDict["contract"] = [
                    "name": contractName,
                    "version": contractVersion
                ]
            }
            if !tab.permissions.isEmpty {
                tabDict["permissions"] = tab.permissions
            }
            // Realm fronts: the signed capability manifest plus a snapshot of
            // this tab's session-only grants. The guest runtime requires both
            // when the front declares host modules.
            if let capabilityManifestJSON = tab.capabilityManifestJSON {
                tabDict["capabilityManifestJSON"] = capabilityManifestJSON
                let capabilitySnapshot = viewModel.capabilitySessionGrants.snapshot(
                    for: tab.id, windowId: viewModel.windowId
                )
                if let snapshot = RealmCapabilitySnapshot.makeJSON(
                    appId: tab.appId,
                    version: nil,
                    declaredCapabilities: tab.permissions,
                    grants: capabilitySnapshot.grants,
                    revision: capabilitySnapshot.revision
                ) {
                    tabDict["capabilitySnapshotJSON"] = snapshot
                }
                // Mint the guest's local storage document from the prepared
                // (resolved) origin when activation produced one, else the
                // tab's own origin (dev fronts).
                if let origin = tab.preparedLocalStorage?.origin ?? tab.localStorageOrigin {
                    tabDict["localStorageDocumentId"] = GuestLocalStorageManager.shared.prepare(
                        tabId: tab.id, reloadKey: tab.reloadNonce,
                        origin: origin,
                        principal: tab.preparedLocalStorage?.principal ?? origin,
                        publisherIdentity: tab.localStoragePublisherIdentity,
                        manifest: capabilityManifestJSON, permissions: tab.permissions
                    )
                }
            }

            // v2.0: Single Engine Structure
            if let unifiedScript = tab.unifiedScript {
                // Prefer the verified bytes from the extracted package
                // directory; falls back to the inline script when unreadable.
                let resolvedScript = GuestScriptResolver.resolvedGuestScript(
                    extractedPath: tab.guestExtractedPath,
                    entry: tab.guestEntry,
                    inlineScript: unifiedScript
                ) ?? unifiedScript
                tabDict[RuntimeTabPropsContract.unifiedScript] = resolvedScript
                tabDict[RuntimeTabPropsContract.rightPanelDefaultVisible] = tab.rightPanelDefaultVisible
            }
            // Legacy: Double Engine Structure
            else if let leftScript = tab.leftPanelScript {
                tabDict["leftPanelScript"] = leftScript
                if let rightScript = tab.rightPanelScript {
                    tabDict["rightPanelScript"] = rightScript
                    tabDict[RuntimeTabPropsContract.rightPanelDefaultVisible] = tab.rightPanelDefaultVisible
                }
            }
            // Compatible old architecture
            else if let guestScript = tab.guestScript {
                tabDict["guestScript"] = guestScript
            }

            // Verified-bytes source (extraction dir + entry) so the runtime
            // can re-read guest bytes without the inline copy.
            if let extractedPath = tab.guestExtractedPath {
                tabDict["guestExtractedPath"] = extractedPath
                if let entry = tab.guestEntry {
                    tabDict["guestEntry"] = entry
                }
            }
        }

        var props = runtimeProperties.root
        props[RuntimeRootPropsContract.tab] = tabDict
        // iOS only mounts this root while the tab is on screen. A cached root
        // receives `isOverviewMode = true` through `updateTabForeground` when
        // the tab leaves the foreground.
        props["isOverviewMode"] = false
        // Preserve the previous UIKit-provided numeric values for iOS layout.
        props[RuntimeBridgeContract.containerWidth] = containerSize.width
        props[RuntimeBridgeContract.containerHeight] = containerSize.height
        props["appId"] = tab.appId ?? ""

        // Merge extra parameters (from openTab (Aggregations to be imported)
        if let additionalProps = tab.additionalProps {
            for (key, value) in additionalProps {
                props[key] = value
            }
        }

        return props
    }

    private static func guestContentKey(for tab: Tab) -> String {
        "\(tab.guestExtractedPath ?? "")|\(tab.guestEntry ?? "")|\(tab.unifiedScript != nil)|\(tab.guestScript != nil)|\(tab.leftPanelScript != nil)"
    }

    private func runtimeDimension(_ value: CGFloat) -> Int32 {
        Int32(clamping: Int(value.rounded()))
    }

    @MainActor
    class Coordinator: NSObject {
        let tab: Tab
        var viewModel: BrowserViewModel
        #if canImport(React)
        var rootView: RCTRootView?
        #endif

        // Scalable Associated Status
        var lastUpdateTime: CFAbsoluteTime = 0
        var lastUpdatedSize: CGSize = .zero
        var lastLeftPanelVisible: Bool? = nil  // Tracks the visible changes on the left panel
        var lastReloadKey: Int = 0             // Track Load State
        var lastCapabilityRevision: Int         // Track session grant snapshot updates
        var lastSafeAreaInsets: RuntimeSafeAreaInsets
        var lastGuestContentKey: String        // Track restored Realm guest script arrival
        var lastIdentity: SingleTabRootIdentity // Track in-place runtime/content swaps
        var lastPropsSize: CGSize = .zero      // Track Last Sync props Size
        var pendingSize: CGSize?
        var throttleWorkItem: DispatchWorkItem?
        var dragEndWorkItem: DispatchWorkItem?

        // Spacing: about 10ms (100fps)
        static let throttleInterval: CFAbsoluteTime = 0.010
        // Drag the end of the decision delay:20ms No change is considered to be the end of drag
        static let dragEndDelay: CFAbsoluteTime = 0.020

        init(
            tab: Tab,
            viewModel: BrowserViewModel,
            safeAreaInsets: RuntimeSafeAreaInsets = .zero,
            identity: SingleTabRootIdentity
        ) {
            self.tab = tab
            self.viewModel = viewModel
            self.lastCapabilityRevision = tab.capabilityRevision
            self.lastSafeAreaInsets = safeAreaInsets
            self.lastGuestContentKey = SingleTabRootRepresentable.guestContentKey(for: tab)
            self.lastIdentity = identity
        }

        deinit {
            throttleWorkItem?.cancel()
            dragEndWorkItem?.cancel()
            logger.debug("[SingleTabRootView] Coordinator deinit for Tab: \(self.tab.title)")
        }

        /// Drag to update: update only Yoga Layout, no trigger. React re-render
        func throttledYogaUpdate(newSize: CGSize, yogaBlock: @escaping (CGSize) -> Void) {
            let now = CFAbsoluteTimeGetCurrent()
            let elapsed = now - lastUpdateTime

            // If the size doesn't change, skip.
            if newSize == lastUpdatedSize {
                return
            }

            // Update immediately if the last update exceeds the current interval Yoga
            if elapsed >= Self.throttleInterval {
                lastUpdateTime = now
                lastUpdatedSize = newSize
                throttleWorkItem?.cancel()
                pendingSize = nil
                yogaBlock(newSize)
            } else {
                // Otherwise, delay to the next suspense cycle
                pendingSize = newSize
                throttleWorkItem?.cancel()

                let workItem = DispatchWorkItem { [weak self] in
                    guard let self = self, let size = self.pendingSize else { return }
                    self.lastUpdateTime = CFAbsoluteTimeGetCurrent()
                    self.lastUpdatedSize = size
                    self.pendingSize = nil
                    yogaBlock(size)
                }
                throttleWorkItem = workItem
                let delay = Self.throttleInterval - elapsed
                DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: workItem)
            }
        }

        /// Update at drag:debounce After Trigger React props Update
        func scheduleDragEndUpdate(propsBlock: @escaping () -> Void) {
            dragEndWorkItem?.cancel()
            let workItem = DispatchWorkItem {
                propsBlock()
            }
            dragEndWorkItem = workItem
            DispatchQueue.main.asyncAfter(deadline: .now() + Self.dragEndDelay, execute: workItem)
        }
    }
}
