import ActriumCore
import CryptoKit
import Foundation
import Security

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
    private let injectedDatabase: GuestLocalStorage?
    private let guestConnection: GuestStorageConnection
    private var publisherDatabase: GuestLocalStorage?
    private let profileDirectory: URL?
    private var resolvedProfileDirectory: URL?
    private let guestRequests = Requests(label: "com.actrium.guest-storage")
    private let publisherRequests = Requests(label: "com.actrium.publisher-trust")
    private let pendingLimit: Int
    private var publisherTrustBusy = false
    private var publisherTrustWaiters: [CheckedContinuation<Void, Never>] = []
    /// Number of queued and running Guest storage requests.
    var pendingOperationCount: Int { guestRequests.pending }
    var pendingPublisherTrustCount: Int { publisherTrustWaiters.count + (publisherTrustBusy ? 1 : 0) }

    init(
        database: GuestLocalStorage? = nil, pendingLimit: Int = 128, profileDirectory: URL? = nil,
        keychain: any GuestStorageKeychain = SystemGuestStorageKeychain()
    ) {
        injectedDatabase = database
        guestConnection = GuestStorageConnection(keychain: keychain)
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
        let open = try opener(for: store)
        return try await withCheckedThrowingContinuation { continuation in
            requests.queue.async {
                continuation.resume(with: Result {
                    if let deadline, DispatchTime.now().uptimeNanoseconds >= deadline { throw GuestStorageDatabaseError.expiredBeforeStart }
                    let database = try open()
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

    private func opener(for store: Store) throws -> @Sendable () throws -> GuestLocalStorage {
        if let injectedDatabase { return { injectedDatabase } }
        let folder = try storageDirectory()
        let publisher = publisherStore(in: folder)
        guard store == .guest else { return { publisher } }
        let url = folder.appendingPathComponent("guest-storage-encrypted.sqlite")
        let guestConnection = guestConnection
        return { try guestConnection.open(at: url, publisher: publisher) }
    }

    private func publisherStore(in folder: URL) -> GuestLocalStorage {
        if let publisherDatabase { return publisherDatabase }
        let database = GuestLocalStorage(path: folder.appendingPathComponent("guest-local-storage.sqlite").path)
        publisherDatabase = database
        return database
    }

    private func storageDirectory() throws -> URL {
        if let resolvedProfileDirectory { return resolvedProfileDirectory }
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
        resolvedProfileDirectory = folder
        return folder
    }
}

/// The owning Guest queue serializes access to the cached connection.
private nonisolated final class GuestStorageConnection: @unchecked Sendable {
    private let keychain: any GuestStorageKeychain
    private var database: GuestLocalStorage?

    init(keychain: any GuestStorageKeychain) {
        self.keychain = keychain
    }

    func open(at url: URL, publisher: GuestLocalStorage) throws -> GuestLocalStorage {
        if let database { return database }
        let account = profileAccount(for: url.deletingLastPathComponent())
        var key = try loadKey(account: account, databaseURL: url)
        defer { key.resetBytes(in: 0..<key.count) }
        let store = try GuestLocalStorage.newEncryptedSplit(path: url.path, publisher: publisher, key: key)
        database = store
        return store
    }

    private func profileAccount(for folder: URL) -> String {
        let path = folder.resolvingSymlinksInPath().path
        return Data(SHA256.hash(data: Data(path.utf8))).base64EncodedString()
    }

    private func loadKey(account: String, databaseURL: URL) throws -> Data {
        if let key = try keychain.key(for: account) { return key }
        if try databaseIsAbsent(at: databaseURL) {
            var key = try generateKey()
            defer { key.resetBytes(in: 0..<key.count) }
            if try keychain.add(key, for: account) { return key }
        }
        // Another Host can persist its key between our first lookup and add.
        guard let key = try keychain.key(for: account) else { throw GuestStorageKeyError.missing }
        return key
    }

    private func databaseIsAbsent(at url: URL) throws -> Bool {
        do {
            _ = try FileManager.default.attributesOfItem(atPath: url.path)
            return false
        } catch let error as CocoaError where [.fileNoSuchFile, .fileReadNoSuchFile].contains(error.code) {
            return true
        }
    }

    private func generateKey() throws -> Data {
        var key = Data(count: 32)
        let status = key.withUnsafeMutableBytes { buffer in
            SecRandomCopyBytes(kSecRandomDefault, buffer.count, buffer.baseAddress!)
        }
        guard status == errSecSuccess else { throw GuestStorageKeyError.generationFailed(status) }
        return key
    }
}
