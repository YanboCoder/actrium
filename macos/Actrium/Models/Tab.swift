import Foundation

private let logger = AppLogger.app

// MARK: - Tab Content Type

/// Native content types rendered by SwiftUI in the main process
enum NativeContentType: Equatable {
    case startPage
}

    /// Tab content type, which selects the rendering engine.
enum TabContentType: Equatable {
    /// React Native application.
    /// - bundleFingerprint: identical applications share a process.
    case reactNative(bundleFingerprint: String)

    /// Web content rendered by WKWebView.
    case web(url: URL)

    /// Native SwiftUI content (runs in main process, no XPC needed)
    case native(type: NativeContentType)

    /// Empty tab with no content.
    case empty
}

/// System tab types for built-in pages (like Chrome's chrome://history)
/// Uses about: URL scheme (e.g., about:history, about:bookmarks)
enum SystemTabType: String, Codable {
    case history
    case bookmarks
    case debug
    case startPage
    case actrDiscovery

    var title: String {
        switch self {
        case .history: return "History"
        case .bookmarks: return "Bookmarks"
        case .debug: return "Debug"
        case .startPage: return "New Tab"
        case .actrDiscovery: return "ACTR Discovery"
        }
    }

    var icon: String {
        switch self {
        case .history: return "clock.arrow.circlepath"
        case .bookmarks: return "bookmark"
        case .debug: return "ladybug"
        case .startPage: return "house"
        case .actrDiscovery: return "point.3.connected.trianglepath.dotted"
        }
    }

    /// The about: URL for this system tab type
    /// e.g., about:history, about:bookmarks, about:blank
    var aboutURL: URL {
        let path: String
        switch self {
        case .history: path = "history"
        case .bookmarks: path = "bookmarks"
        case .debug: path = "debug"
        case .startPage: path = "blank"
        case .actrDiscovery: path = "actr-discovery"
        }
        return URL(string: "about:\(path)")!
    }

    /// Parse a URL to get the corresponding SystemTabType
    /// Returns nil if the URL is not a valid about: URL for system apps
    static func from(url: URL) -> SystemTabType? {
        guard url.scheme == "about" else { return nil }
        // about: URLs have the path in the "path" component (e.g., about:history -> path = "history")
        // Note: URL(string: "about:history")?.path returns "history"
        let path = url.path.isEmpty ? url.absoluteString.replacingOccurrences(of: "about:", with: "") : url.path
        switch path {
        case "history": return .history
        case "bookmarks": return .bookmarks
        case "debug": return .debug
        case "blank": return .startPage
        case "actr-discovery": return .actrDiscovery
        default: return nil
        }
    }
}

struct Tab: Identifiable {
    let id: UUID
    var title: String
    var url: URL?
    var appId: String?
    /// The signed Realm Profile authorizing the installed runtime.
    var realmProfileSigner: (realmName: String, keyId: String)?
    /// Per-tab Service actr endpoint supplied after Attach.
    var serviceCallUrl: String?
    /// The companion SSE endpoint exposed by an HTTP Service gateway. Native
    /// actr-backed tabs leave both URLs nil and use RealmService events.
    var serviceEventsUrl: String? {
        guard let serviceCallUrl,
              var components = URLComponents(string: serviceCallUrl),
              components.path.hasSuffix("/call") else { return nil }
        components.path = String(components.path.dropLast("/call".count)) + "/events"
        return components.url?.absoluteString
    }
    /// Host-designated permission to use the legacy ACTR_CALL bridge.
    var legacyActrBridge: Bool = false
    var htmlContent: String?
    var actrOpenFailure: ActrOpenFailure?
    var actrOpenRetryId: UUID?

    /// System tab type (nil for regular tabs, set for built-in pages like History/Bookmarks)
    var systemTabType: SystemTabType?

    /// Tab group ID (nil if not in a group)
    var groupId: UUID?

    /// Guest application script (deprecated; use the panel scripts instead).
    var guestScript: String?

    /// Left panel script (menu.js) for the legacy dual-engine architecture.
    var leftPanelScript: String?

    /// Right extension panel script (ext.js) for the legacy dual-engine architecture.
    var rightPanelScript: String?

    /// v2.0 unified script (unified-app.js) for the single-engine architecture.
    var unifiedScript: String?

    /// Verified-bytes source for the renderer (15-B B4, 05 §8.2): digest-addressed
    /// extraction directory of the package this tab renders. The renderer prefers
    /// reading the guest bytes from this cache directory and falls back to the
    /// inline `unifiedScript` text below.
    var guestExtractedPath: String?

    /// Workload entry (relative to `guestExtractedPath`) from the package manifest.
    var guestEntry: String?

    /// Raw capability manifest from the verified package payload.
    var capabilityManifestJSON: String?
    var localStorageOrigin: String?
    var localStoragePublisherIdentity: String?
    var preparedLocalStorage: PreparedLocalStorage?

    /// Incremented when the Native capability snapshot changes.
    var capabilityRevision: Int

    /// Phase 1 contracts used for host prompts and version compatibility.
    var contractName: String?
    var contractVersion: Int?

    /// Phase 1 permissions used for host prompts and future gating.
    var permissions: [String]

    /// Reload counter passed to React Native as a remount key.
    var reloadNonce: Int
    var historyPageIndex = 0

    /// Whether the left panel is visible by default.
    var leftPanelDefaultVisible: Bool

    /// Whether the right panel is visible by default.
    var rightPanelDefaultVisible: Bool

    /// Background color for this tab (Hex format: "#rrggbb")
    var backgroundColor: String

    /// Custom app icon (SF Symbol name) - can be set by RCTNApp
    var appIcon: String?

    /// Application identity captured from the host-verified package manifest at
    /// tab creation. Unlike `title` (which a guest can update at runtime), this
    /// is immutable guest-independent identity for host prompts such as the
    /// capability permission requester name. Only host code may replace it
    /// (e.g. same-tab content replacement with a verified package).
    var verifiedAppName: String?

    init(
        title: String,
        id: UUID = UUID(),
        url: URL? = nil,
        appId: String? = nil,
        serviceCallUrl: String? = nil,
        legacyActrBridge: Bool = false,
        htmlContent: String? = nil,
        systemTabType: SystemTabType? = nil,
        groupId: UUID? = nil,
        guestScript: String? = nil,
        leftPanelScript: String? = nil,
        rightPanelScript: String? = nil,
        unifiedScript: String? = nil,
        guestExtractedPath: String? = nil,
        guestEntry: String? = nil,
        capabilityManifestJSON: String? = nil,
        localStorageOrigin: String? = nil,
        localStoragePublisherIdentity: String? = nil,
        preparedLocalStorage: PreparedLocalStorage? = nil,
        capabilityRevision: Int = 0,
        contractName: String? = nil,
        contractVersion: Int? = nil,
        permissions: [String] = [],
        reloadNonce: Int = 0,
        leftPanelDefaultVisible: Bool = true,
        rightPanelDefaultVisible: Bool = false,
        backgroundColor: String? = nil,
        appIcon: String? = nil,
        verifiedAppName: String? = nil
    ) {
        self.id = id
        self.title = title
        self.url = url
        self.appId = appId
        self.serviceCallUrl = serviceCallUrl
        self.legacyActrBridge = legacyActrBridge
        self.htmlContent = htmlContent
        self.systemTabType = systemTabType
        self.groupId = groupId
        self.guestScript = guestScript
        self.leftPanelScript = leftPanelScript
        self.rightPanelScript = rightPanelScript
        self.unifiedScript = unifiedScript
        self.guestExtractedPath = guestExtractedPath
        self.guestEntry = guestEntry
        self.capabilityManifestJSON = capabilityManifestJSON
        self.localStorageOrigin = localStorageOrigin
        self.localStoragePublisherIdentity = localStoragePublisherIdentity
        self.preparedLocalStorage = preparedLocalStorage
        self.capabilityRevision = capabilityRevision
        self.contractName = contractName
        self.contractVersion = contractVersion
        self.permissions = permissions
        self.reloadNonce = reloadNonce
        self.leftPanelDefaultVisible = leftPanelDefaultVisible
        self.rightPanelDefaultVisible = rightPanelDefaultVisible
        // Until a page reports its own theme color, the content area is a
        // blank page: white, like an empty document, rather than a dark
        // placeholder that reads as a failed load.
        self.backgroundColor = backgroundColor ?? "#ffffff"
        self.appIcon = appIcon
        self.verifiedAppName = verifiedAppName
    }

    // MARK: - Content Type Detection

    /// Determines tab content type.
    /// The system error page takes precedence over the failed navigation's URL.
    var contentType: TabContentType {
        if actrOpenFailure != nil {
            return .reactNative(bundleFingerprint: "system.actr-error")
        }
        let result: TabContentType

        // 1. Check for an HTTP(S) Web URL.
        if let url = url, url.scheme == "http" || url.scheme == "https" {
            result = .web(url: url)
        }
        // 2. Check for a React Native application with script content.
        else if let fingerprint = bundleFingerprint {
            result = .reactNative(bundleFingerprint: fingerprint)
        }
        // 3. startPage is native SwiftUI; other system pages remain React Native.
        else if let systemType = systemTabType {
            switch systemType {
            case .startPage:
                result = .native(type: .startPage)
            case .history, .bookmarks, .debug, .actrDiscovery:
                result = .reactNative(bundleFingerprint: "system.\(systemType.rawValue)")
            }
        }
        // 4. Empty tab.
        else {
            result = .empty
        }

        return result
    }

    /// Bundle fingerprint identifying a React Native application for XPC reuse.
    var bundleFingerprint: String? {
        // Prefer the unifiedScript hash as the fingerprint.
        if let script = unifiedScript {
            return "script.\(script.stableHash)"
        }

        // Legacy fallback: use leftPanelScript or guestScript.
        if let script = leftPanelScript ?? guestScript {
            return "legacy.\(script.stableHash)"
        }

        // contractName identifies Host/Guest compatibility, not the application.
        // Using it as a process fingerprint can co-locate unrelated applications
        // and mismatch Overview/tab content with titles.
        if let name = contractName {
            return "contract.\(name)"
        }

        return nil
    }

    /// Generates a random dark hexadecimal color.
    static func generateRandomColor() -> String {
        let hue = Double.random(in: 0...360)
        let saturation = Double.random(in: 0.5...0.7)  // 50-70%
        let lightness = Double.random(in: 0.15...0.2)  // 15-20%

        // Convert HSL to RGB.
        let rgb = hslToRGB(h: hue, s: saturation, l: lightness)

        // Convert RGB to hexadecimal.
        let r = Int(rgb.r * 255)
        let g = Int(rgb.g * 255)
        let b = Int(rgb.b * 255)
        let hexColor = String(format: "#%02x%02x%02x", r, g, b)

        logger.debug("Generated random background color: \(hexColor) from HSL(\(Int(hue)), \(Int(saturation * 100))%, \(Int(lightness * 100))%)")
        return hexColor
    }

    /// HSL-to-RGB helper.
    private static func hslToRGB(h: Double, s: Double, l: Double) -> (r: Double, g: Double, b: Double) {
        let c = (1 - abs(2 * l - 1)) * s
        let x = c * (1 - abs((h / 60).truncatingRemainder(dividingBy: 2) - 1))
        let m = l - c / 2

        var r: Double, g: Double, b: Double

        switch h {
        case 0..<60:
            (r, g, b) = (c, x, 0)
        case 60..<120:
            (r, g, b) = (x, c, 0)
        case 120..<180:
            (r, g, b) = (0, c, x)
        case 180..<240:
            (r, g, b) = (0, x, c)
        case 240..<300:
            (r, g, b) = (x, 0, c)
        default:
            (r, g, b) = (c, 0, x)
        }

        return (r + m, g + m, b + m)
    }
}
