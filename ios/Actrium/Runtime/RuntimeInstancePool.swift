import Foundation
import UIKit

private let logger = AppLogger.reactNative

/// In-process pool of RN runtime instances keyed by content fingerprint.
///
/// Mirrors the allocation rules of the macOS `RendererProcessPool`
/// (reuse → canonicalize → create, plus a tab→instance map), minus the
/// process-model concerns: no process limit, no LRU eviction, no prewarming.
///
/// Not actor-isolated, matching the previous `ActriumReactNativeHost`: every
/// caller (SwiftUI representables, `BrowserViewModel`) runs on the main
/// thread, where RN factory work must happen anyway.
final class RuntimeInstancePool {
    static let shared = RuntimeInstancePool()

    static let systemFingerprintPrefix = "system."

    /// Fixed fingerprint for the legacy multi-tab host
    /// (`ReactNativeTabHostView`), keeping its single-root behavior unchanged.
    static let legacyHostFingerprint = "legacy.host"

    private var instances: [String: RuntimeInstance] = [:]
    private var tabInstanceMap: [UUID: String] = [:]

    /// Internal (not private) so unit tests can build isolated pools instead
    /// of sharing `shared` state.
    init() {}

    /// System pages share one instance regardless of the concrete page type.
    static func canonicalFingerprint(_ fingerprint: String) -> String {
        fingerprint.hasPrefix(systemFingerprintPrefix)
            ? systemFingerprintPrefix + "*"
            : fingerprint
    }

    /// Returns the instance hosting `tabId`, creating and binding one when
    /// needed. Reuses the tab's current instance when the fingerprint matches;
    /// otherwise detaches the tab from its previous instance first.
    func instance(for tabId: UUID, fingerprint: String) -> RuntimeInstance {
        let canonical = Self.canonicalFingerprint(fingerprint)

        if let currentKey = tabInstanceMap[tabId],
           let current = instances[currentKey] {
            if currentKey == canonical {
                return current
            }
            // Fingerprint changed (e.g. tab reloaded with new content):
            // detach from the previous instance before rebinding.
            current.destroyTab(tabId: tabId)
            tabInstanceMap.removeValue(forKey: tabId)
        }

        let instance: RuntimeInstance
        if let existing = instances[canonical] {
            instance = existing
        } else {
            instance = RuntimeInstance(fingerprint: canonical)
            instances[canonical] = instance
            logger.notice("🧩 [Native] RuntimeInstancePool created instance: \(canonical) (total: \(self.instances.count))")
        }
        tabInstanceMap[tabId] = canonical
        return instance
    }

    /// Returns the instance for a non-tab-bound host (legacy multi-tab root).
    func instance(for fingerprint: String) -> RuntimeInstance {
        let canonical = Self.canonicalFingerprint(fingerprint)
        if let existing = instances[canonical] {
            return existing
        }
        let instance = RuntimeInstance(fingerprint: canonical)
        instances[canonical] = instance
        logger.notice("🧩 [Native] RuntimeInstancePool created instance: \(canonical) (total: \(self.instances.count))")
        return instance
    }

    /// Removes the tab's root view from whichever instance hosts it.
    func destroyTab(tabId: UUID) {
        guard let key = tabInstanceMap.removeValue(forKey: tabId) else { return }
        instances[key]?.destroyTab(tabId: tabId)
    }

    /// The root view already created for a tab, if any.
    func cachedView(tabId: UUID) -> UIView? {
        guard let key = tabInstanceMap[tabId] else { return nil }
        return instances[key]?.cachedView(tabId: tabId)
    }

    /// Routes JS evaluation to the instance hosting the tab.
    func executeJS(tabId: UUID, code: String) {
        guard let key = tabInstanceMap[tabId] else { return }
        instances[key]?.executeJS(tabId: tabId, code: code)
    }

    // MARK: - Test introspection

    /// Number of live runtime instances.
    var instanceCount: Int { instances.count }

    /// Canonical fingerprint the tab is currently bound to, if any.
    func fingerprint(for tabId: UUID) -> String? {
        tabInstanceMap[tabId]
    }

    /// Whether an instance exists for the given (already canonical) fingerprint.
    func hasInstance(forCanonical fingerprint: String) -> Bool {
        instances[fingerprint] != nil
    }
}
