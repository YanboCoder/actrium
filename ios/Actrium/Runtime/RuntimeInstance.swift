import Foundation
import UIKit
import React
import React_RCTAppDelegate
import ReactAppDependencyProvider

private let logger = AppLogger.reactNative

// Easy Log Functions - Output to os.Logger(and optional remote servers)
/// Convenience logging helpers.
///
/// - Always logs to `os.Logger`.
/// - Only forwards to the remote log server in DEBUG (to avoid production noise / PII risk).
private func nlog(_ message: String) {
    logger.debug(message)
    #if DEBUG
    NativeLogger.nativeLog(message)
    #endif
}

private func nnotice(_ message: String) {
    logger.notice(message)
    #if DEBUG
    NativeLogger.nativeLog(message)
    #endif
}

private func nwarn(_ message: String) {
    logger.warning(message)
    #if DEBUG
    NativeLogger.nativeWarn(message)
    #endif
}

private func nerror(_ message: String) {
    logger.error(message)
    #if DEBUG
    NativeLogger.nativeError(message)
    #endif
}

private func nfault(_ message: String) {
    logger.fault(message)
    #if DEBUG
    NativeLogger.nativeError(message)
    #endif
}

final class ActriumReactNativeFactoryDelegate: RCTDefaultReactNativeFactoryDelegate {
    override init() {
        super.init()
        self.dependencyProvider = RCTAppDependencyProvider()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func bundleURL() -> URL? {
        #if DEBUG
        // Forced to leave while developing Metro(Supporting heat loads);Debug The environment is not going back offline. runtime.jsbundle(avoiding to expire) bundle Result"Whitescreen Unrendered")
        // 🟢 Special attention is paid to: iPad The real thing is, when you debug it,RCTBundleURLProvider Yeah. IP:Port The Analysis of Unstable
        // Direct Construct URL It's to make sure iPad It's a very precise connection. Mac Metro (8082) The surest way to do it.
        let packagerHost = ProcessInfo.processInfo.environment["ACTR_METRO_HOST"] ?? "localhost" // Or fill it in. Mac Local area network IP Address
        let port = ProcessInfo.processInfo.environment["ACTR_METRO_PORT"].flatMap(Int.init) ?? 8082
        // index-system.tsx registers the RuntimeApp router (StandaloneGuestApp
        // for ACTR fronts); index.ts is a black-screen stub kept for shells
        // that have not migrated to the system runtime yet.
        let url = URL(string: "http://\(packagerHost):\(port)/index-system.bundle?platform=ios&dev=true&minify=false")

        print("🌐 [Native] Force Pointing Metro URL: \(url?.absoluteString ?? "nil")")
        return url
        #else
        // Release offline bundle. Not "main.jsbundle": that collides with the
        // RN default product and Xcode errors "Multiple commands produce …".
        // The name must match the --bundle-output file name produced by
        // ios/Scripts/* (af, test-build.sh, upload-testflight.sh).
        return Bundle.main.url(forResource: "runtime", withExtension: "jsbundle")
        #endif
    }

    override func sourceURL(for bridge: RCTBridge) -> URL? {
        return bundleURL()
    }
}

/// A single RN runtime instance: one factory + one bridge + the per-tab root
/// view cache. Method shapes mirror `actrium_ipc.proto`
/// (load_content / update_viewport / destroy_tab / execute_js) so the
/// in-process calls can later move behind XPC without changing the contract.
final class RuntimeInstance {
    /// Canonical pool fingerprint this instance was created for.
    let fingerprint: String

    static let startupWatchdogInterval: TimeInterval = 10
    static let heartbeatWatchdogInterval: TimeInterval = 5

    private let factoryDelegate: ActriumReactNativeFactoryDelegate
    private let factory: RCTReactNativeFactory
    private var bridge: RCTBridge?
    private var javaScriptDidFailObserver: NSObjectProtocol?
    private var viewCache: [UUID: RCTRootView] = [:]
    private(set) var isDestroyed = false

    /// Native modules receive the internal RCTCxxBridge, while RCTRootView
    /// exposes its parent RCTBridge. Resolve the module's bridge so heartbeat
    /// identity comparisons use the same object on both sides.
    var bridgeIdentity: ObjectIdentifier? {
        guard let bridge else { return nil }
        let runtimeBridge = (bridge.module(forName: "RuntimeWatchdog") as? RuntimeWatchdog)?.bridge ?? bridge
        return ObjectIdentifier(runtimeBridge)
    }

    /// Monotonic timestamps keep watchdog decisions independent of wall-clock
    /// changes. The startup deadline is replaced by the first JS heartbeat.
    let createdAtUptime: TimeInterval
    private(set) var firstHeartbeatUptime: TimeInterval?
    private(set) var lastHeartbeatUptime: TimeInterval?
    private(set) var watchdogDeadlineUptime: TimeInterval

    init(
        fingerprint: String,
        createdAtUptime: TimeInterval = ProcessInfo.processInfo.systemUptime
    ) {
        self.fingerprint = fingerprint
        self.createdAtUptime = createdAtUptime
        self.watchdogDeadlineUptime = createdAtUptime + Self.startupWatchdogInterval
        nnotice("🏗️ [Native] RuntimeInstance Initialize: \(fingerprint)")

        #if DEBUG
        // macOS RN: LogBox/RedBox Possible trigger on some versions UIBlock Unusual (e.g.) NULL CGColor) , which leads to UI No Rendering
        // Disable it first RedBox(LogBox.show And you'll be. gate) avoids affecting the main interface rendering.
        RCTRedBoxSetEnabled(false)
        nwarn("🧪 [Native] Debug: Disabled RedBox/LogBox(avoidance) UIBlock Unusual White Screen)")
        #endif

        factoryDelegate = ActriumReactNativeFactoryDelegate()
        factory = RCTReactNativeFactory(delegate: factoryDelegate)
        nnotice("✅ [Native] Factory Create finished (\(fingerprint))")
    }

    /// load_content: returns the tab's cached root view, creating it on first
    /// use with `config` as the initial properties.
    func loadContent(tabId: UUID, config: [String: Any]) -> UIView {
        if let cachedView = viewCache[tabId] {
            nlog("♻️ [Native] Use Cache RootView: \(tabId)")
            return cachedView
        }

        nnotice("📱 [Native] Yes Tab \(tabId) Create New RootView (\(fingerprint))")
        let rootView = createRootView(initialProperties: config)
        if let rctRootView = rootView as? RCTRootView {
            viewCache[tabId] = rctRootView
        }
        return rootView
    }

    /// update_viewport: resize the tab's root view and re-run Yoga layout.
    func updateViewport(tabId: UUID, size: CGSize) {
        guard !isDestroyed,
              let rootView = viewCache[tabId],
              size.width > 0, size.height > 0 else { return }

        let newFrame = CGRect(origin: .zero, size: size)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        rootView.frame = newFrame
        rootView.bounds = newFrame
        CATransaction.commit()

        if let uiManager = (rootView.bridge as RCTBridge?)?.uiManager {
            uiManager.setSize(size, for: rootView)
        }
        rootView.setNeedsLayout()
        rootView.layoutIfNeeded()
    }

    /// destroy_tab: drop the cached root view for the tab.
    func destroyTab(tabId: UUID) {
        if viewCache.removeValue(forKey: tabId) != nil {
            nlog("🗑️ [Native] Remove Tab Cache View: \(tabId)")
            // I can do extra cleaning here.
        }
    }

    /// Records a heartbeat only after the pool has matched this exact bridge.
    func recordHeartbeat(at uptime: TimeInterval) {
        guard !isDestroyed else { return }
        if firstHeartbeatUptime == nil {
            firstHeartbeatUptime = uptime
        }
        lastHeartbeatUptime = uptime
        watchdogDeadlineUptime = uptime + Self.heartbeatWatchdogInterval
    }

    /// Tears the whole instance down without waiting for RN's asynchronous JS
    /// teardown. A blocked legacy JS thread cannot be forcibly terminated, but
    /// invalidating this bridge detaches its shell and lets the pool replace it.
    func destroy() {
        guard !isDestroyed else { return }
        isDestroyed = true
        nnotice("🧹 [Native] Destroy RuntimeInstance: \(fingerprint)")
        if let javaScriptDidFailObserver {
            NotificationCenter.default.removeObserver(javaScriptDidFailObserver)
            self.javaScriptDidFailObserver = nil
        }
        viewCache.removeAll()
        let bridge = self.bridge
        self.bridge = nil
        bridge?.invalidate()
    }

    deinit {
        if let javaScriptDidFailObserver {
            NotificationCenter.default.removeObserver(javaScriptDidFailObserver)
        }
    }

    /// The root view already created for a tab, if any.
    /// Snapshotting reads through this so it can never instantiate a view as a
    /// side effect.
    func cachedView(tabId: UUID) -> UIView? {
        viewCache[tabId]
    }

    /// execute_js: forward to RuntimeApp's DEVTOOLS_EVAL handler on this
    /// instance's own bridge.
    func executeJS(tabId: UUID, code: String) {
        guard !isDestroyed, let bridge = self.bridge else { return }

        // Send event to RuntimeApp to evaluate in the specific engine
        bridge.enqueueJSCall(
            "RCTDeviceEventEmitter",
            method: "emit",
            args: [
                "DEVTOOLS_EVAL",
                [
                    "tabId": tabId.uuidString,
                    "code": code
                ]
            ],
            completion: nil
        )
    }

    /// Creates an uncached root view (legacy multi-tab host).
    func createRootView(initialProperties: [String: Any]) -> UIView {
        nnotice("📱 [Native] Create RootView,module name: RuntimeApp (\(fingerprint))")

        let rootView = factory.rootViewFactory.view(
            withModuleName: "RuntimeApp",
            initialProperties: initialProperties,
            launchOptions: nil
        )

        if let rctRootView = rootView as? RCTRootView {
            let bridge = rctRootView.bridge
            if self.bridge !== bridge {
                if let javaScriptDidFailObserver {
                    NotificationCenter.default.removeObserver(javaScriptDidFailObserver)
                }
                self.bridge = bridge
                javaScriptDidFailObserver = NotificationCenter.default.addObserver(
                    forName: .RCTJavaScriptDidFailToLoad,
                    object: bridge,
                    queue: .main
                ) { [weak self, weak bridge] notification in
                    guard let self, !self.isDestroyed, self.bridge === bridge else { return }
                    if let error = notification.userInfo?["error"] as? Error {
                        nerror("❌ [Native] JS Loading failed: \(error.localizedDescription)")
                    }
                }
            }

            nnotice("✅ [Native] RCTRootView Created successfully")

            #if DEBUG
            // Disable RN Dev Menu Default Shortcut Keys (%2)Cmd+D, Cmd+I)
            // We use our own. DevTools Replace
            if let devMenu = bridge.module(forName: "DevMenu") as? RCTDevMenu {
                devMenu.hotkeysEnabled = false
            }

            // Use RCTDevSettings Configure Disable Shake Gestures
            if let devSettings = bridge.devSettings {
                devSettings.isShakeToShowDevMenuEnabled = false
            }
            #endif

            // Set Background Transparent
            rctRootView.backgroundColor = UIColor.clear


            // Delayed inspection JavaScript Load successful
            DispatchQueue.main.asyncAfter(deadline: .now() + 2.0) { [weak self, weak rctRootView, weak bridge] in
                guard let self, let rctRootView,
                      !self.isDestroyed, self.bridge === bridge else { return }

                // Manually repaired RCTRootContentView It's... frame
                let contentView = rctRootView.contentView
                let parentFrame = rctRootView.bounds
                contentView.frame = parentFrame
                contentView.setNeedsLayout()
                contentView.layoutIfNeeded()
            }

            DispatchQueue.main.asyncAfter(deadline: .now() + 5.0) { [weak self, weak rctRootView, weak bridge] in
                guard let self, let rctRootView,
                      !self.isDestroyed, self.bridge === bridge else { return }

                // Recursive print view level
                func logSubviews(_ view: UIView, depth: Int = 0) {
                    let indent = String(repeating: "  ", count: depth)
                    for (index, subview) in view.subviews.enumerated() {
                        nlog("\(indent)[\(index)] \(type(of: subview)) - frame: \(subview.frame.size)")
                        logSubviews(subview, depth: depth + 1)
                    }
                }
                logSubviews(rctRootView)

                // Inspection RCTRootContentView Subview
                let contentView = rctRootView.contentView
                if contentView.subviews.isEmpty {
                    nerror("❌ [Native] ContentView No subview!React Probably unrendered")
                    nerror("👉 [Native] Debug: Confirm Metro Started (`cd Actrium/ActriumRuntime && bun run start`);Release: Ensure generated `runtime.jsbundle`")
                } else {
                }
            }
        } else {
            nfault("❌ [Native] RootView No, it's not. RCTRootView Type")
        }

        return rootView
    }
}
