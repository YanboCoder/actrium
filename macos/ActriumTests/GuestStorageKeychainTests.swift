import ActriumCore
import Foundation
import Security
import Synchronization
import Testing
@testable import Actrium

@MainActor
struct GuestStorageKeychainTests {
    @Test func guestStartsWithAnEncryptedDatabaseAndLeavesThePlaintextFilesAlone() async throws {
        let directory = try temporaryProfile()
        defer { try? FileManager.default.removeItem(at: directory) }
        let legacy = GuestLocalStorage(path: directory.appendingPathComponent("guest-local-storage.sqlite").path)
        let split = GuestLocalStorage.newSplit(
            path: directory.appendingPathComponent("guest-storage.sqlite").path, publisher: legacy
        )
        try legacy.setItem(origin: "guest", key: "key", value: "legacy")
        try split.setItem(origin: "guest", key: "key", value: "split")

        let keychain = InMemoryGuestStorageKeychain()
        let database = GuestStorageDatabase(profileDirectory: directory, keychain: keychain)
        #expect(try await read(database) == nil)
        try await write(database)
        let reopened = GuestStorageDatabase(profileDirectory: directory, keychain: keychain)
        #expect(try await read(reopened) == "encrypted")
        #expect(try legacy.getItem(origin: "guest", key: "key") == "legacy")
        #expect(try split.getItem(origin: "guest", key: "key") == "split")
    }

    @Test func missingWrongOrUnavailableKeyPreservesAnExistingDatabase() async throws {
        let directory = try temporaryProfile()
        defer { try? FileManager.default.removeItem(at: directory) }
        let keychain = InMemoryGuestStorageKeychain()
        try await write(GuestStorageDatabase(profileDirectory: directory, keychain: keychain))
        let file = directory.appendingPathComponent("guest-storage-encrypted.sqlite")
        let bytes = try Data(contentsOf: file)
        let reopened = GuestStorageDatabase(profileDirectory: directory, keychain: InMemoryGuestStorageKeychain())
        await #expect(throws: GuestStorageKeyError.missing) { try await read(reopened) }
        let unavailable = GuestStorageDatabase(
            profileDirectory: directory, keychain: InMemoryGuestStorageKeychain(failure: .unavailable(errSecNotAvailable))
        )
        await #expect(throws: GuestStorageKeyError.unavailable(errSecNotAvailable)) { try await read(unavailable) }
        let wrong = GuestStorageDatabase(
            profileDirectory: directory, keychain: InMemoryGuestStorageKeychain(fallback: Data(repeating: 19, count: 32))
        )
        await #expect(throws: GuestLocalStorageError.DatabaseUnlockFailed(
            message: "The local storage database could not be unlocked."
        )) { try await read(wrong) }
        #expect(try Data(contentsOf: file) == bytes)
        #expect(try await read(GuestStorageDatabase(profileDirectory: directory, keychain: keychain)) == "encrypted")
    }

    @Test func failingToPersistAKeyDoesNotCreateTheDatabase() async throws {
        let directory = try temporaryProfile()
        defer { try? FileManager.default.removeItem(at: directory) }
        let keychain = InMemoryGuestStorageKeychain(addFailure: .unavailable(errSecNotAvailable))
        let database = GuestStorageDatabase(profileDirectory: directory, keychain: keychain)
        await #expect(throws: GuestStorageKeyError.unavailable(errSecNotAvailable)) { try await write(database) }
        #expect(try FileManager.default.contentsOfDirectory(atPath: directory.path).isEmpty)
    }

    @Test func concurrentOpenersUseTheSamePersistedKey() async throws {
        let directory = try temporaryProfile()
        defer { try? FileManager.default.removeItem(at: directory) }
        let keychain = InMemoryGuestStorageKeychain()
        let first = GuestStorageDatabase(profileDirectory: directory, keychain: keychain)
        let second = GuestStorageDatabase(profileDirectory: directory, keychain: keychain)
        async let firstWrite: Void = write(first)
        async let secondRead = read(second)
        _ = try await (firstWrite, secondRead)
        #expect(try await read(second) == "encrypted")
    }

    private func temporaryProfile() throws -> URL {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    private func write(_ database: GuestStorageDatabase) async throws {
        try await database.run { try $0.setItem(origin: "guest", key: "key", value: "encrypted") }
    }

    private func read(_ database: GuestStorageDatabase) async throws -> String? {
        try await database.run { try $0.getItem(origin: "guest", key: "key") }
    }
}

final class InMemoryGuestStorageKeychain: GuestStorageKeychain {
    private let items = Mutex<[String: Data]>([:])
    private let fallback: Data?
    private let failure: GuestStorageKeyError?
    private let addFailure: GuestStorageKeyError?

    init(fallback: Data? = nil, failure: GuestStorageKeyError? = nil, addFailure: GuestStorageKeyError? = nil) {
        self.fallback = fallback
        self.failure = failure
        self.addFailure = addFailure
    }

    func key(for account: String) throws -> Data? {
        if let failure { throw failure }
        return items.withLock { $0[account] ?? fallback }
    }

    func add(_ key: Data, for account: String) throws -> Bool {
        if let addFailure { throw addFailure }
        return items.withLock { items in
            guard items[account] == nil else { return false }
            items[account] = key
            return true
        }
    }
}
