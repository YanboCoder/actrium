import ActriumCore
import Foundation

enum GuestStorageDatabaseError: Error { case busy, expiredBeforeStart }

/// Runs Guest and Publisher operations on independent queues.
@MainActor
final class GuestStorageDatabase {
    private enum Store { case guest, publisher }

    private final class Requests {
        let queue: DispatchQueue
        var pending = 0

        init(label: String) {
            queue = DispatchQueue(label: label, qos: .userInitiated)
        }
    }

    static let shared = GuestStorageDatabase()
    private var guestDatabase: GuestLocalStorage?
    private var publisherDatabase: GuestLocalStorage?
    private let profileDirectory: URL?
    private let guestRequests = Requests(label: "com.actrium.guest-storage")
    private let publisherRequests = Requests(label: "com.actrium.publisher-trust")
    private let pendingLimit: Int
    private var publisherTrustBusy = false
    private var publisherTrustWaiters: [CheckedContinuation<Void, Never>] = []
    /// Number of queued and running Guest storage requests.
    var pendingOperationCount: Int { guestRequests.pending }
    var pendingPublisherTrustCount: Int { publisherTrustWaiters.count + (publisherTrustBusy ? 1 : 0) }

    init(database: GuestLocalStorage? = nil, pendingLimit: Int = 128, profileDirectory: URL? = nil) {
        guestDatabase = database
        publisherDatabase = database
        self.pendingLimit = pendingLimit
        self.profileDirectory = profileDirectory
    }

    func run<T: Sendable>(deadline: UInt64? = nil, _ operation: @escaping @Sendable (GuestLocalStorage) throws -> T) async throws -> T {
        try await run(on: .guest, deadline: deadline, operation)
    }

    private func run<T: Sendable>(
        on store: Store, deadline: UInt64? = nil,
        _ operation: @escaping @Sendable (GuestLocalStorage) throws -> T
    ) async throws -> T {
        if let deadline, DispatchTime.now().uptimeNanoseconds >= deadline { throw GuestStorageDatabaseError.expiredBeforeStart }
        let requests = switch store {
        case .guest: guestRequests
        case .publisher: publisherRequests
        }
        guard requests.pending < pendingLimit else { throw GuestStorageDatabaseError.busy }
        requests.pending += 1
        defer { requests.pending -= 1 }
        let database = try open(store)
        return try await withCheckedThrowingContinuation { continuation in
            requests.queue.async {
                continuation.resume(with: Result {
                    if let deadline, DispatchTime.now().uptimeNanoseconds >= deadline { throw GuestStorageDatabaseError.expiredBeforeStart }
                    return try operation(database)
                })
            }
        }
    }

    func acceptPublisherProfile(body: String, domain: String, previousPins: String? = nil, previousProfile: String? = nil) async throws -> PublisherProfileAcceptance {
        try await withPublisherTrust {
            try await run(on: .publisher) {
                try $0.acceptPublisherProfile(body: body, domain: domain, previousPinsJson: previousPins, previousProfileBody: previousProfile)
            }
        }
    }

    /// Serialize Publisher updates with the final validation-and-activation operation.
    func withPublisherTrust<T>(_ operation: () async throws -> T) async throws -> T {
        if publisherTrustBusy {
            guard publisherTrustWaiters.count < pendingLimit else { throw GuestStorageDatabaseError.busy }
            await withCheckedContinuation { publisherTrustWaiters.append($0) }
        } else {
            publisherTrustBusy = true
        }
        defer {
            if publisherTrustWaiters.isEmpty { publisherTrustBusy = false }
            else { publisherTrustWaiters.removeFirst().resume() }
        }
        try Task.checkCancellation()
        return try await operation()
    }

    func acceptedPublisherPins(domain: String) async throws -> String? {
        try await run(on: .publisher) { try $0.acceptedPublisherPins(domain: domain) }
    }

    func acceptedPublishers(domains: [String]) async throws -> [PublisherProfileInfo] {
        try await run(on: .publisher) { try $0.acceptedPublishers(domains: domains) }
    }

    func resolveSignedOrigin(_ origin: String, publisherIdentity: String? = nil, migrationApproval: String? = nil) async throws -> String {
        try await run { try $0.resolveSignedOrigin(origin: origin, publisherIdentity: publisherIdentity, migrationApproval: migrationApproval) }
    }

    func migrationToken(_ origin: String, publisherIdentity: String) async throws -> String? {
        try await run { try $0.storageMigrationToken(origin: origin, publisherIdentity: publisherIdentity) }
    }

    func keepSeparate(_ origin: String, publisherIdentity: String) async throws -> String {
        try await run { try $0.keepStorageSeparate(origin: origin, publisherIdentity: publisherIdentity) }
    }

    private func open(_ store: Store) throws -> GuestLocalStorage {
        switch store {
        case .guest:
            if let guestDatabase { return guestDatabase }
            let folder = try storageDirectory()
            let database = GuestLocalStorage.newSplit(
                path: folder.appendingPathComponent("guest-storage.sqlite").path,
                publisher: publisherStore(in: folder)
            )
            guestDatabase = database
            return database
        case .publisher:
            if let publisherDatabase { return publisherDatabase }
            return publisherStore(in: try storageDirectory())
        }
    }

    private func publisherStore(in folder: URL) -> GuestLocalStorage {
        if let publisherDatabase { return publisherDatabase }
        let database = GuestLocalStorage(path: folder.appendingPathComponent("guest-local-storage.sqlite").path)
        publisherDatabase = database
        return database
    }

    private func storageDirectory() throws -> URL {
        let folder: URL
        if let profileDirectory {
            folder = profileDirectory
        } else {
            let support = try FileManager.default.url(
                for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true
            )
            folder = DatabaseManager.appDataDirectory(in: support)
        }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        return folder
    }
}
