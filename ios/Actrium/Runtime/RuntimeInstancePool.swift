import Foundation
import UIKit
import Combine

private let logger = AppLogger.reactNative

/// In-process pool of RN runtime instances keyed by content fingerprint.
///
/// Mirrors the allocation rules of the macOS `RendererProcessPool`
/// (reuse → canonicalize → create, plus a tab→instance map). Content
/// instances are capped per device memory tier; idle (tab-less) instances
/// are kept in an LRU and reclaimed first when the cap is hit or the system
/// delivers a memory warning. The system instance and the legacy host are
/// exempt from the cap.
///
/// A per-instance watchdog allows ten seconds for bundle startup, then
/// requires a heartbeat at least every five seconds. Timed-out instances are
/// destroyed without clearing tab metadata; active fingerprints publish a
/// rebuild generation so their SwiftUI roots can lazily create a replacement.
///
/// Not actor-isolated, matching the previous `ActriumReactNativeHost`: every
/// caller (SwiftUI representables, `BrowserViewModel`) runs on the main
/// thread, where RN factory work must happen anyway.
final class RuntimeInstancePool: ObservableObject {
    static let shared = RuntimeInstancePool()

    static let systemFingerprintPrefix = "system."

    /// Fixed fingerprint for the legacy multi-tab host
    /// (`ReactNativeTabHostView`), keeping its single-root behavior unchanged.
    static let legacyHostFingerprint = "legacy.host"

    /// Cap for content instances (system/legacy instances are exempt):
    /// 3 on devices with ≤4GB RAM, 5 otherwise.
    static var defaultMaxContentInstances: Int {
        ProcessInfo.processInfo.physicalMemory <= 4 * 1024 * 1024 * 1024 ? 3 : 5
    }

    private var instances: [String: RuntimeInstance] = [:]
    private var tabInstanceMap: [UUID: String] = [:]
    /// Last time each instance was bound, reused, or lost its last tab —
    /// the LRU clock for idle eviction.
    private var lastUsed: [String: Date] = [:]
    private let maxContentInstances: Int
    private var memoryWarningObserver: NSObjectProtocol?

    private var watchdogWorkItems: [String: DispatchWorkItem] = [:]
    private let schedulesWatchdogs: Bool
    private let nowProvider: () -> TimeInterval

    /// Monotonically increasing rebuild tokens keyed by canonical fingerprint.
    /// A timeout changes only the affected fingerprint's token.
    @Published private(set) var rebuildGenerations: [String: Int] = [:]

    /// Internal (not private) so unit tests can build isolated pools instead
    /// of sharing `shared` state. Tests disable callbacks and inject uptime.
    init(
        maxContentInstances: Int = RuntimeInstancePool.defaultMaxContentInstances,
        observeMemoryWarnings: Bool = true,
        scheduleWatchdogs: Bool = true,
        now: @escaping () -> TimeInterval = { ProcessInfo.processInfo.systemUptime }
    ) {
        self.maxContentInstances = maxContentInstances
        self.schedulesWatchdogs = scheduleWatchdogs
        self.nowProvider = now
        if observeMemoryWarnings {
            memoryWarningObserver = NotificationCenter.default.addObserver(
                forName: UIApplication.didReceiveMemoryWarningNotification,
                object: nil,
                queue: .main
            ) { [weak self] _ in
                self?.evictAllIdleInstances(reason: "memory warning")
            }
        }
    }

    deinit {
        if let memoryWarningObserver {
            NotificationCenter.default.removeObserver(memoryWarningObserver)
        }
        watchdogWorkItems.values.forEach { $0.cancel() }
    }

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
                lastUsed[currentKey] = Date()
                return current
            }
            // Fingerprint changed (e.g. tab reloaded with new content):
            // detach from the previous instance before rebinding.
            current.destroyTab(tabId: tabId)
            tabInstanceMap.removeValue(forKey: tabId)
            lastUsed[currentKey] = Date()
        }

        let instance: RuntimeInstance
        if let existing = instances[canonical] {
            instance = existing
            lastUsed[canonical] = Date()
        } else {
            makeRoomForNewContentInstance(canonical: canonical)
            instance = createInstance(canonical: canonical)
        }
        tabInstanceMap[tabId] = canonical
        return instance
    }

    /// Returns the instance for a non-tab-bound host (legacy multi-tab root).
    func instance(for fingerprint: String) -> RuntimeInstance {
        let canonical = Self.canonicalFingerprint(fingerprint)
        if let existing = instances[canonical] {
            lastUsed[canonical] = Date()
            return existing
        }
        makeRoomForNewContentInstance(canonical: canonical)
        return createInstance(canonical: canonical)
    }

    private func createInstance(canonical: String) -> RuntimeInstance {
        let instance = RuntimeInstance(fingerprint: canonical, createdAtUptime: nowProvider())
        instances[canonical] = instance
        lastUsed[canonical] = Date()
        logger.notice("🧩 [Native] RuntimeInstancePool created instance: \(canonical) (total: \(self.instances.count))")
        scheduleWatchdog(for: canonical, instance: instance)
        return instance
    }

    /// Removes the tab's root view from whichever instance hosts it.
    func destroyTab(tabId: UUID) {
        guard let key = tabInstanceMap.removeValue(forKey: tabId) else { return }
        instances[key]?.destroyTab(tabId: tabId)
        // The instance may have become idle just now; start its LRU clock.
        lastUsed[key] = Date()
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

    // MARK: - Watchdog

    /// Called by RuntimeWatchdog on the main queue. No tab ID is involved:
    /// every root view sharing this bridge shares its heartbeat.
    func recordHeartbeat(bridgeIdentity: ObjectIdentifier) {
        guard let match = instances.first(where: { $0.value.bridgeIdentity == bridgeIdentity }) else {
            // A callback from an invalidated bridge must not feed a replacement.
            return
        }
        recordHeartbeat(for: match.key, instance: match.value, at: nowProvider())
    }

    /// Identity-checked core kept separate from bridge lookup for deterministic
    /// tests, including late callbacks from a destroyed instance.
    func recordHeartbeat(for canonical: String, instance: RuntimeInstance, at uptime: TimeInterval) {
        guard instances[canonical] === instance else { return }
        instance.recordHeartbeat(at: uptime)
        scheduleWatchdog(for: canonical, instance: instance)
    }

    /// Deadline evaluation is independent from GCD scheduling so tests can
    /// advance monotonic time without sleeping.
    func checkWatchdogs(now uptime: TimeInterval) {
        for (canonical, instance) in Array(instances)
        where instance.watchdogDeadlineUptime <= uptime {
            guard instances[canonical] === instance else { continue }
            let hasBoundTabs = tabCount(forCanonical: canonical) > 0
            logger.error("⏱️ [Native] Runtime watchdog expired: \(canonical); rebuilding=\(hasBoundTabs)")
            removeInstance(canonical: canonical, instance: instance)
            if hasBoundTabs {
                // Keep tabInstanceMap and BrowserViewModel metadata intact.
                rebuildGenerations[canonical, default: 0] += 1
            }
        }
    }

    private func scheduleWatchdog(for canonical: String, instance: RuntimeInstance) {
        guard schedulesWatchdogs, instances[canonical] === instance else { return }
        watchdogWorkItems.removeValue(forKey: canonical)?.cancel()

        let delay = max(0, instance.watchdogDeadlineUptime - nowProvider())
        let workItem = DispatchWorkItem { [weak self, weak instance] in
            guard let self, let instance,
                  self.instances[canonical] === instance else { return }
            let uptime = self.nowProvider()
            if uptime < instance.watchdogDeadlineUptime {
                self.scheduleWatchdog(for: canonical, instance: instance)
            } else {
                self.checkWatchdogs(now: uptime)
            }
        }
        watchdogWorkItems[canonical] = workItem
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: workItem)
    }

    func rebuildGeneration(for fingerprint: String) -> Int {
        rebuildGenerations[Self.canonicalFingerprint(fingerprint), default: 0]
    }

    // MARK: - Eviction

    /// The system instance and the legacy host never count against the cap
    /// and are never evicted by memory pressure.
    private func isExempt(_ canonical: String) -> Bool {
        canonical.hasPrefix(Self.systemFingerprintPrefix)
            || canonical == Self.legacyHostFingerprint
    }

    private func tabCount(forCanonical canonical: String) -> Int {
        tabInstanceMap.values.reduce(0) { $0 + ($1 == canonical ? 1 : 0) }
    }

    /// Reclaim idle content instances (LRU first) until the content-instance
    /// count is below the cap. Instances still hosting tabs are never
    /// evicted here — active demand may temporarily exceed the cap, and the
    /// next allocation retries the reclaim. Exempt instances (system pages,
    /// the legacy host) do not consume cap slots, so allocating one never
    /// triggers a reclaim.
    private func makeRoomForNewContentInstance(canonical: String) {
        guard !isExempt(canonical) else { return }
        var contentCount = instances.keys.filter { !isExempt($0) }.count
        guard contentCount >= maxContentInstances else { return }
        for key in idleContentInstancesByLRU() where contentCount >= maxContentInstances {
            evict(canonical: key, reason: "instance cap (\(maxContentInstances))")
            contentCount -= 1
        }
    }

    /// Reclaims every content instance that currently hosts no tab (memory
    /// warning path).
    func evictAllIdleInstances(reason: String) {
        for key in idleContentInstancesByLRU() {
            evict(canonical: key, reason: reason)
        }
    }

    private func idleContentInstancesByLRU() -> [String] {
        instances.keys
            .filter { !isExempt($0) && tabCount(forCanonical: $0) == 0 }
            .sorted { (lastUsed[$0] ?? .distantPast) < (lastUsed[$1] ?? .distantPast) }
    }

    private func evict(canonical: String, reason: String) {
        guard let instance = instances[canonical] else { return }
        logger.notice("♻️ [Native] RuntimeInstancePool evicted instance: \(canonical) (\(reason))")
        removeInstance(canonical: canonical, instance: instance)
    }

    private func removeInstance(canonical: String, instance: RuntimeInstance) {
        guard instances[canonical] === instance else { return }
        watchdogWorkItems.removeValue(forKey: canonical)?.cancel()
        instances.removeValue(forKey: canonical)
        lastUsed.removeValue(forKey: canonical)
        instance.destroy()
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
