import ActriumCore
import CryptoKit
import Foundation
import Testing
@testable import Actrium

@MainActor
struct PublisherStorageRecoveryTests {
    @Test func aDatabaseCommitBeforePreferenceMirroringRecoversAfterRestart() async throws {
        let suite = "publisher-recovery-\(UUID().uuidString)"
        let preferences = try #require(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let path = directory.appendingPathComponent("storage.sqlite").path
        let initial = try PublisherStorageFixture.profile(rotated: false)
        _ = try AppProfileStore.acceptPublisher(body: initial, domain: "publisher.example", preferences: preferences)
        let identity: String
        let canonical: String
        do {
            let core = GuestLocalStorage(path: path)
            let database = GuestStorageDatabase(database: core)
            let accepted = try await database.acceptPublisherProfile(body: initial, domain: "publisher.example")
            identity = try #require(accepted.profile.storageIdentity)
            let key = try PublisherStorageFixture.key(3).publicKey.rawRepresentation.base64EncodedString()
            canonical = try await database.resolveSignedOrigin("signed:\(key):publisher.example/counter", publisherIdentity: identity)
            try core.setItem(origin: canonical, key: "theme", value: "dark")
            _ = try await database.acceptPublisherProfile(body: PublisherStorageFixture.profile(rotated: true), domain: "publisher.example")
        }
        // Reopening models a crash after Core committed but before preferences were updated.
        let reopened = GuestLocalStorage(path: path)
        let body = try PublisherStorageFixture.profileAfterRemovingOldProfileKey()
        let recovered = try await AppProfileStore.acceptPublisher(
            body: body, domain: "publisher.example", preferences: preferences,
            database: GuestStorageDatabase(database: reopened)
        )
        #expect(recovered.storageIdentity == identity)
        #expect(try reopened.getItem(origin: canonical, key: "theme") == "dark")
        #expect(preferences.dictionary(forKey: "actr.acceptedPublisherProfile.publisher.example")?["body"] as? String == body)
        let key = try PublisherStorageFixture.key(4).publicKey.rawRepresentation
        try await AppProfileStore.requirePublisherKey(key, domain: "publisher.example", database: GuestStorageDatabase(database: reopened))
    }

    @Test func publisherTrustRemainsAvailableWhenTheGuestDatabaseCannotOpen() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let guestPath = directory.appendingPathComponent("guest-storage-encrypted.sqlite", isDirectory: true)
        try FileManager.default.createDirectory(at: guestPath, withIntermediateDirectories: false)
        let publisherPath = directory.appendingPathComponent("guest-local-storage.sqlite").path
        let existing = GuestLocalStorage(path: publisherPath)
        let accepted = try existing.acceptPublisherProfile(
            body: PublisherStorageFixture.profile(rotated: false), domain: "publisher.example",
            previousPinsJson: nil, previousProfileBody: nil
        )
        let identity = try #require(accepted.profile.storageIdentity)

        let database = GuestStorageDatabase(
            profileDirectory: directory,
            keychain: InMemoryGuestStorageKeychain(fallback: Data(repeating: 42, count: 32))
        )
        do {
            _ = try await database.run { try $0.getItem(origin: "guest", key: "theme") }
            Issue.record("The Guest database opened a directory.")
        } catch GuestLocalStorageError.DatabaseFailure {
        }
        let restored = try await database.acceptedPublishers(domains: ["publisher.example"])
        #expect(restored.first?.storageIdentity == identity)

        let rotated = try await database.acceptPublisherProfile(
            body: PublisherStorageFixture.profile(rotated: true), domain: "publisher.example"
        )
        #expect(rotated.profile.storageIdentity == identity)
        let latestKey = try PublisherStorageFixture.key(4).publicKey.rawRepresentation
        try await AppProfileStore.requirePublisherKey(latestKey, domain: "publisher.example", database: database)
    }

    @Test func publisherWorksWhileGuestRequestsFillTheirQueue() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let database = GuestStorageDatabase(
            pendingLimit: 1, profileDirectory: directory, keychain: InMemoryGuestStorageKeychain()
        )
        let first = try await database.acceptPublisherProfile(
            body: PublisherStorageFixture.profile(rotated: false), domain: "publisher.example"
        )
        let (entered, signalEntered) = AsyncStream<Void>.makeStream()
        let resume = DispatchSemaphore(value: 0)
        let guest = Task {
            try await database.run { store in
                signalEntered.yield(())
                guard resume.wait(timeout: .now() + 5) == .success else {
                    throw GuestStorageDatabaseError.expiredBeforeStart
                }
                try store.setItem(origin: "guest", key: "theme", value: "dark")
            }
        }
        defer { resume.signal() }
        var entries = entered.makeAsyncIterator()
        await entries.next()
        await #expect(throws: GuestStorageDatabaseError.self) {
            try await database.run { try $0.getItem(origin: "guest", key: "theme") }
        }
        let stored = try await database.acceptedPublishers(domains: ["publisher.example"])
        #expect(stored.first?.storageIdentity == first.profile.storageIdentity)
        let rotated = try await database.acceptPublisherProfile(
            body: PublisherStorageFixture.profile(rotated: true), domain: "publisher.example"
        )
        #expect(rotated.profile.storageIdentity == first.profile.storageIdentity)
        resume.signal()
        try await guest.value
    }

    @Test func registeredDatabaseTrustRepairsAnUnreadablePreferenceCache() async throws {
        let suite = "publisher-cache-repair-\(UUID().uuidString)"
        let preferences = try #require(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let database = GuestStorageDatabase(database: GuestLocalStorage(path: ":memory:"))
        let initial = try await database.acceptPublisherProfile(
            body: PublisherStorageFixture.profile(rotated: true), domain: "publisher.example"
        )
        let cacheKey = "actr.acceptedPublisherProfile.publisher.example"
        preferences.set(["pins": ["unreadable": true], "body": 42], forKey: cacheKey)
        let body = try PublisherStorageFixture.profileAfterRemovingOldProfileKey()
        let accepted = try await AppProfileStore.acceptPublisher(
            body: body, domain: "publisher.example", preferences: preferences, database: database
        )
        #expect(accepted.storageIdentity == initial.profile.storageIdentity)
        #expect(preferences.dictionary(forKey: cacheKey)?["body"] as? String == body)
        #expect(preferences.dictionary(forKey: cacheKey)?["pins"] is String)
    }
}
