import Foundation
import os

nonisolated final class RendererFileIO: Sendable {
    enum Failure: LocalizedError {
        case busy

        var errorDescription: String? { "Too many file operations are in progress. Try again when one finishes." }
    }

    private struct Usage {
        var byTab: [UUID: Int] = [:]
        var total = 0
    }

    private let usage = OSAllocatedUnfairLock(initialState: Usage())
    private let workers = OperationQueue()
    private let maxPerTab: Int
    private let maxTotal: Int

    // Allow a ten-file selection to request thumbnails alongside a preview and an upload.
    init(maxPerTab: Int = 12, maxTotal: Int = 24) {
        self.maxPerTab = maxPerTab
        self.maxTotal = maxTotal
        workers.maxConcurrentOperationCount = 4
        workers.qualityOfService = .utility
    }

    func reserve(tabId: UUID) throws -> Lease {
        try usage.withLock { usage in
            guard usage.total < maxTotal, usage.byTab[tabId, default: 0] < maxPerTab else { throw Failure.busy }
            usage.total += 1
            usage.byTab[tabId, default: 0] += 1
        }
        return Lease(owner: self, tabId: tabId)
    }

    private func release(tabId: UUID) {
        usage.withLock { usage in
            let remaining = usage.byTab[tabId, default: 0] - 1
            usage.byTab[tabId] = remaining > 0 ? remaining : nil
            usage.total -= 1
        }
    }

    final class Lease: Sendable {
        private let owner: RendererFileIO
        private let tabId: UUID

        fileprivate init(owner: RendererFileIO, tabId: UUID) {
            self.owner = owner
            self.tabId = tabId
        }

        deinit { owner.release(tabId: tabId) }

        func perform<Value: Sendable>(_ operation: @escaping @Sendable () throws -> Value) async throws -> Value {
            let result = PendingResult<Value>()
            return try await withTaskCancellationHandler {
                try await withCheckedThrowingContinuation { continuation in
                    guard result.install(continuation) else { return }
                    owner.workers.addOperation { [self] in
                        // A cancelled waiter can return before a blocking system call exits.
                        defer { withExtendedLifetime(self) {} }
                        guard result.isWaiting else { return }
                        result.finish(Result(catching: operation))
                    }
                }
            } onCancel: {
                result.finish(.failure(CancellationError()))
            }
        }
    }
}

private nonisolated final class PendingResult<Value: Sendable>: Sendable {
    private enum State {
        case new
        case waiting(CheckedContinuation<Value, any Error>)
        case finished
    }

    private let state = OSAllocatedUnfairLock(initialState: State.new)

    var isWaiting: Bool { state.withLock { if case .waiting = $0 { true } else { false } } }

    func install(_ continuation: CheckedContinuation<Value, any Error>) -> Bool {
        let installed = state.withLock { state in
            guard case .new = state else { return false }
            state = .waiting(continuation)
            return true
        }
        if !installed { continuation.resume(throwing: CancellationError()) }
        return installed
    }

    func finish(_ result: Result<Value, any Error>) {
        let continuation = state.withLock { state -> CheckedContinuation<Value, any Error>? in
            defer { state = .finished }
            guard case .waiting(let continuation) = state else { return nil }
            return continuation
        }
        continuation?.resume(with: result)
    }
}
