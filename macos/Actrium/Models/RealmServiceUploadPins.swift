import ActrBindings
import Foundation
import os

nonisolated final class RealmServiceUploadScope: Sendable {
    let reloadKey: Int
    private let active = OSAllocatedUnfairLock(initialState: true)

    init(reloadKey: Int = 0) { self.reloadKey = reloadKey }

    var isCurrent: Bool { active.withLock { $0 } }

    func invalidate() { active.withLock { $0 = false } }
}

/// Upload transactions are scoped to one renderer of a verified Front binding.
nonisolated struct RealmServiceUploadPins<Peer: Sendable> {
    struct Entry {
        let route: String
        let expires: ContinuousClock.Instant
        let scope: RealmServiceUploadScope
        var peer: Peer?
        var busy = true
        var submitted = false
    }

    private var entries: [UUID: Entry] = [:]

    mutating func reserve(
        _ id: UUID, route: String, scope: RealmServiceUploadScope, now: ContinuousClock.Instant = .now
    ) throws {
        guard scope.isCurrent else { throw unavailable() }
        entries = entries.filter { $0.value.scope.isCurrent && ($0.value.busy || $0.value.expires > now) }
        guard entries[id] == nil, entries.count < 8 else {
            throw RealmServiceError(message: "Too many active Service uploads.")
        }
        entries[id] = Entry(route: route, expires: now + .seconds(300), scope: scope)
    }

    mutating func pin(_ id: UUID, peer: Peer) throws {
        guard isActive(id) else { throw unavailable() }
        entries[id]?.peer = peer
    }

    mutating func acquire(_ id: UUID, scope: RealmServiceUploadScope, sending: Bool) throws -> (peer: Peer, route: String) {
        guard let entry = entries[id], entry.scope === scope, isActive(id), !entry.busy, let peer = entry.peer else {
            throw unavailable()
        }
        guard !sending || !entry.submitted else {
            throw RealmServiceError(message: "A file send was already attempted. Start a new upload.")
        }
        entries[id]?.busy = true
        // A partial send can have delivered some chunks. Reusing the same stream
        // would restart at sequence one. A failed send requires a new upload.
        if sending { entries[id]?.submitted = true }
        return (peer, entry.route)
    }

    mutating func release(_ id: UUID) {
        entries[id]?.busy = false
    }

    func isActive(_ id: UUID) -> Bool {
        entries[id].map { $0.scope.isCurrent && $0.expires > .now } ?? false
    }

    mutating func close(_ id: UUID, scope: RealmServiceUploadScope) {
        guard entries[id]?.scope === scope else { return }
        entries.removeValue(forKey: id)
    }

    mutating func invalidate(where matches: (Peer) -> Bool) {
        entries = entries.filter { entry in
            guard let peer = entry.value.peer else { return true }
            return !matches(peer)
        }
    }

    mutating func removeAll() {
        entries.removeAll()
    }

    private func unavailable() -> RealmServiceError {
        RealmServiceError(message: "The Service upload is no longer available or is busy.")
    }
}

nonisolated struct RealmServiceUploadChunks: Sequence {
    let file: Data
    let chunkSize: Int

    static func ranges(start: Int = 0, end: Int, chunkSize: Int) -> some Sequence<(UInt64, Range<Int>)> {
        stride(from: start, to: end, by: chunkSize).lazy.enumerated().map { sequence, offset in
            (UInt64(sequence) + 1, offset..<offset + Swift.min(chunkSize, end - offset))
        }
    }

    func makeIterator() -> AnyIterator<(sequence: UInt64, payload: Data)> {
        var ranges = Self.ranges(start: file.startIndex, end: file.endIndex, chunkSize: chunkSize).makeIterator()
        return AnyIterator { ranges.next().map { ($0.0, file.subdata(in: $0.1)) } }
    }
}

nonisolated enum RealmServiceUploadDeadline {
    static func run(for timeout: Duration, send: @escaping @Sendable () async throws -> Void) async throws {
        try await withThrowingTaskGroup(of: Void.self) { tasks in
            tasks.addTask { try await send() }
            tasks.addTask {
                try await Task.sleep(for: timeout)
                throw ActrBindings.ActrError.TimedOut
            }
            defer { tasks.cancelAll() }
            _ = try await tasks.next()
        }
    }
}
