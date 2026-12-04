import Testing
@testable import Actrium

struct RendererRecoveryAttemptsTests {
    @Test func consecutiveCrashesReachTheRetryLimit() {
        var recovery = RendererRecoveryAttempts()
        let start = ContinuousClock.now

        for attempt in 1...3 {
            let crash = start.advanced(by: .seconds(attempt))
            #expect(recovery.begin(at: crash) == attempt)
            recovery.recordReady(at: crash)
        }
        #expect(recovery.begin(at: start.advanced(by: .seconds(4))) == nil)
    }

    @Test func stableRendererGetsAFreshRetryBudget() {
        var recovery = RendererRecoveryAttempts()
        let start = ContinuousClock.now

        for crashNumber in 0..<4 {
            let crash = start.advanced(by: .seconds(crashNumber * 20))
            #expect(recovery.begin(at: crash) == 1)
            recovery.recordReady(at: crash.advanced(by: .seconds(1)))
        }
    }

    @Test func elapsedTimeWithoutARendererDoesNotResetRetries() {
        var recovery = RendererRecoveryAttempts()
        let start = ContinuousClock.now

        for attempt in 1...3 {
            let failure = start.advanced(by: .seconds(attempt * 20))
            #expect(recovery.begin(at: failure) == attempt)
        }
        #expect(recovery.begin(at: start.advanced(by: .seconds(80))) == nil)
    }
}
