import Foundation

struct CapabilitySessionGrantSnapshot: Equatable {
    let grants: [String: String]
    let revision: Int
}

/// In-memory, per-tab capability decisions for the current application run.
final class CapabilitySessionGrantStore {
    static let shared = CapabilitySessionGrantStore()

    private var decisions: [UUID: [String: String]] = [:]
    private(set) var revision = 1

    @discardableResult
    func recordDecision(tabId: UUID, capability: String, granted: Bool) -> CapabilitySessionGrantSnapshot {
        revision += 1
        decisions[tabId, default: [:]][capability] = granted ? "granted" : "denied"
        return snapshot(for: tabId)
    }

    func snapshot(for tabId: UUID) -> CapabilitySessionGrantSnapshot {
        CapabilitySessionGrantSnapshot(grants: decisions[tabId] ?? [:], revision: revision)
    }

    func clear(tabId: UUID) {
        guard decisions.removeValue(forKey: tabId) != nil else { return }
        revision += 1
    }
}
