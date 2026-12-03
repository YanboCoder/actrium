import Foundation

/// iOS-local Realm Service DTOs. The macOS originals live in the ActriumIPC
/// package, which only supports macOS; the iOS shell talks to its bindings
/// in-process, so only the fields the binding actually consumes are kept.
/// The upload fields of the macOS call DTO are not ported (no renderer file
/// upload on iOS yet).

/// One admitted Service call from the guest's `service.call` / `service.callJSON`.
struct RealmServiceCall: Equatable, Sendable {
    static let defaultTimeoutMs: Int64 = 30_000

    let route: String
    let payload: Data
    let timeoutMs: Int64

    init(route: String, payload: Data, timeoutMs: Int64) {
        self.route = route
        self.payload = payload
        self.timeoutMs = timeoutMs
    }
}

/// A structured Service call failure, safe to deliver to the guest.
struct RealmServiceFailure: Error, Equatable, Sendable {
    let code: String
    let message: String
    let details: [String: String]?

    init(code: String, message: String, details: [String: String]? = nil) {
        self.code = code
        self.message = message
        self.details = details
    }

    init(error: Error) {
        let nsError = error as NSError
        self.init(
            code: "\(nsError.domain)#\(nsError.code)",
            message: nsError.localizedDescription,
            details: nil
        )
    }
}

/// A guest's registration for a declared Service event topic, or for one
/// Service DataStream reply (`streamId` set, `events` empty).
struct RealmServiceEventSubscription: Equatable, Sendable {
    let id: UUID
    let events: [String]
    let streamId: String?

    init(id: UUID = UUID(), events: [String], streamId: String? = nil) {
        self.id = id
        self.events = events
        self.streamId = streamId
    }

    /// Same rule as the macOS ActriumIPC DTO; the JS bridge relies on it.
    static func isValidStreamID(_ streamID: String) -> Bool {
        streamID.range(of: #"\A[A-Za-z0-9_-]{1,128}\z"#, options: .regularExpression) != nil
    }
}

/// One delivery to the guest: a Service event payload, or one reply chunk of
/// the DataStream named by `event` (with `sequence`).
struct RealmServiceEvent: Equatable, Sendable {
    let subscriptionId: UUID
    let event: String
    let payload: Data
    let sequence: UInt64
    let failure: RealmServiceFailure?

    init(
        subscriptionId: UUID,
        event: String,
        payload: Data,
        sequence: UInt64 = 0,
        failure: RealmServiceFailure? = nil
    ) {
        self.subscriptionId = subscriptionId
        self.event = event
        self.payload = payload
        self.sequence = sequence
        self.failure = failure
    }
}

/// Shared selection policy for Service reply streams: a registration and any
/// call on its tab must use the same Service, and peer loss is only believed
/// after two consecutive missed probes.
nonisolated enum RealmServiceReplySelection {
    /// A reply registration and any call on its tab must use the same Service.
    /// A discovery that was already in flight must also honor a newer pin.
    static func resolve<Connection: Sendable>(
        isolation: isolated (any Actor)? = #isolation,
        pinned: () -> Connection?,
        discover: () async throws -> Connection
    ) async throws -> Connection {
        if let connection = pinned() { return connection }
        do {
            let candidate = try await discover()
            return pinned() ?? candidate
        } catch {
            if let connection = pinned() { return connection }
            throw error
        }
    }

    static func isPeerMissing<Peer: Equatable>(_ target: Peer, candidates: [Peer], limit: Int) -> Bool {
        candidates.count < limit && !candidates.contains(target)
    }

    static func waitForPeerLoss(
        isolation: isolated (any Actor)? = #isolation,
        waitForCheck: () async throws -> Void,
        isPeerMissing: () async throws -> Bool,
        onDiscoveryError: (Error) -> Void
    ) async -> Bool {
        var previousProbeMissed = false
        while !Task.isCancelled {
            do {
                try await waitForCheck()
            } catch {
                return false
            }
            guard !Task.isCancelled else { return false }
            do {
                let missing = try await isPeerMissing()
                // A transient signaling disconnect can remove an otherwise
                // healthy Service from one discovery result.
                if missing && previousProbeMissed { return !Task.isCancelled }
                previousProbeMissed = missing
            } catch {
                guard !Task.isCancelled else { return false }
                previousProbeMissed = false
                onDiscoveryError(error)
            }
        }
        return false
    }
}
