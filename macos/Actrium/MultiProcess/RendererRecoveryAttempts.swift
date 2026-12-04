nonisolated struct RendererRecoveryAttempts {
    private static let stableInterval: Duration = .seconds(10)

    private(set) var count = 0
    private var recoveredAt: ContinuousClock.Instant?

    mutating func recordReady(at now: ContinuousClock.Instant = .now) {
        if count > 0, recoveredAt == nil {
            recoveredAt = now
        }
    }

    mutating func begin(at now: ContinuousClock.Instant = .now) -> Int? {
        if let recoveredAt, recoveredAt.duration(to: now) >= Self.stableInterval {
            count = 0
        }
        recoveredAt = nil
        guard count < 3 else { return nil }
        count += 1
        return count
    }
}
