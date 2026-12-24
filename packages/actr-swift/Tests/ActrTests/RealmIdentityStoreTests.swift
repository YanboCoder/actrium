@testable import Actr
import Foundation
import CryptoKit
import Security
import Testing

@Suite(.serialized)
struct RealmIdentityStoreTests {
    @Test(.enabled(if: ProcessInfo.processInfo.environment["ACTR_MOBILE_FIXTURE"] != nil,
        "Requires the real Issuer fixture; run tests/e2e/actr/mobile-membership/run.sh ios"))
    func realIssuerJoinHostRegisterAndRevoke() async throws {
        let path = try #require(ProcessInfo.processInfo.environment["ACTR_MOBILE_FIXTURE"])
        let file = path.hasPrefix("/") ? URL(fileURLWithPath: path) :
            try FileManager.default.url(for: .cachesDirectory, in: .userDomainMask,
                appropriateFor: nil, create: true).appendingPathComponent("issuer-fixture.json")
        let fixture = try JSONDecoder().decode([String: String].self, from: Data(contentsOf: file))
        if !path.hasPrefix("/") { try FileManager.default.removeItem(at: file) }
        let realm = try #require(fixture["realm"])
        let issuer = try #require(fixture["issuer"])
        let provider = try #require(fixture["provider_id"])
        let signaling = try #require(fixture["signaling"])
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let service = "io.actrium.membership-test." + UUID().uuidString
        let a = RealmIdentityStore(directory: root.appendingPathComponent("a"), service: service)
        let b = RealmIdentityStore(directory: root.appendingPathComponent("b"), service: service)
        defer {
            try? a.forgetForRejoin(realm: realm); try? b.forgetForRejoin(realm: realm)
            try? FileManager.default.removeItem(at: root)
        }
        let ma = try a.membership(realm: realm, providerId: provider, issuer: issuer, allowInsecureDevelopment: true)
        let mb = try b.membership(realm: realm, providerId: provider, issuer: issuer, allowInsecureDevelopment: true)
        func json(_ text: String) throws -> [String: Any] {
            try #require(JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any])
        }
        let invitation = try #require(fixture["invite"])
        let joined = try json(await ma.join(invite: invitation, label: "Swift A"))
        #expect(try json(await ma.join(invite: invitation, label: "retry"))["key_id"] as? String == ma.keyId())
        let memberId = try #require(joined["member_id"] as? String)
        let add = try json(await ma.inviteClient(memberId: memberId,
            expiresAt: ISO8601DateFormatter().string(from: Date().addingTimeInterval(900))))
        _ = try await mb.join(invite: #require(add["invite"] as? String), label: "Swift B")
        #expect(ma.keyId() != mb.keyId())
        func register(_ member: RealmMembership, _ observer: (any CredentialObserver)? = nil) async throws -> ActrNode {
            let file = root.appendingPathComponent("runtime.toml")
            try """
            [deployment]
            realm = "\(realm)"
            [issuer_endpoint]
            url = "\(issuer)"
            [signaling]
            url = "\(signaling)"
            [hyper]
            data_dir = "\(root.appendingPathComponent(member.keyId()).path)"
            [hyper.trust]
            kind = "dev_only"
            """.write(to: file, atomically: true, encoding: .utf8)
            return try await ActrNode.linked(config: file.path, type: ActrType(publisher: "sdk", name: "device", version: "1.0.0"),
                workload: dynamicWorkload(lifecycle: MembershipWorkload(), credential: observer), mobileLifecycleObservers: [], membership: member)
        }
        let observerA = RenewalObserver()
        let observerB = RenewalObserver()
        let refA = try await register(ma, observerA).start()
        let refB = try await register(mb, observerB).start()
        for _ in 0..<600 {
            let countA = await observerA.count
            let countB = await observerB.count
            if countA >= 2 && countB >= 2 { break }
            try await Task.sleep(nanoseconds: 100_000_000)
        }
        #expect(await observerA.count >= 2)
        #expect(await observerB.count >= 2)
        let beforeRevoke = await observerB.count
        _ = try await mb.revokeClient(keyId: ma.keyId())
        do {
            _ = try await ma.members()
            Issue.record("revoked client accepted")
        } catch RealmMembershipError.Rejected(_, let code) {
            #expect(code == "client_revoked")
        }
        do {
            _ = try await register(ma)
            Issue.record("revoked client registered")
        } catch is ActrError { }
        _ = try await register(mb)
        _ = try await mb.members()
        for _ in 0..<600 {
            if await observerB.count > beforeRevoke { break }
            try await Task.sleep(nanoseconds: 100_000_000)
        }
        #expect(await observerB.count > beforeRevoke)
        try await Task.sleep(nanoseconds: 10_000_000_000)
        await refA.stop(); await refB.stop()
    }
    @Test func installationRealmRestartResetAndBackupIsolation() async throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let service = "io.actrium.membership-test." + UUID().uuidString
        defer {
            try? FileManager.default.removeItem(at: root)
            SecItemDelete([kSecClass: kSecClassGenericPassword, kSecAttrService: service] as CFDictionary)
        }
        let a = RealmIdentityStore(directory: root.appendingPathComponent("a"), service: service)
        let b = RealmIdentityStore(directory: root.appendingPathComponent("b"), service: service)
        func member(_ store: RealmIdentityStore, _ realm: String = "one@example.com") throws -> RealmMembership {
            try store.membership(realm: realm, providerId: "provider.example", issuer: "https://issuer.example")
        }
        let old = try member(a)
        #expect(old.keyId() == (try member(RealmIdentityStore(directory: root.appendingPathComponent("a"), service: service))).keyId())
        #expect(old.keyId() != (try member(b)).keyId())
        #expect(old.keyId() != (try member(a, "two@example.com")).keyId())
        let excluded = try root.appendingPathComponent("a").resourceValues(forKeys: [.isExcludedFromBackupKey])
        #expect(excluded.isExcludedFromBackup == true)
        try a.forgetForRejoin(realm: "one@example.com")
        #expect(old.keyId() != (try member(a)).keyId())
        do {
            _ = try await old.members()
            Issue.record("stale signer must not sign with replacement key")
        } catch RealmMembershipError.KeyUnavailable { }
        // Losing the Keychain entry while keeping installation data fails closed.
        let installation = try String(contentsOf: root.appendingPathComponent("a/installation"), encoding: .utf8)
        let digest = SHA256.hash(data: Data("one@example.com".utf8)).map { String(format: "%02x", $0) }.joined()
        let deleted = SecItemDelete([kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: installation + "." + digest,
            kSecAttrService as String: service, kSecAttrSynchronizable as String: false] as CFDictionary)
        #expect(deleted == errSecSuccess)
        #expect(throws: (any Error).self) { try member(a) }
    }

    #if os(macOS)
    @Test func macOSSameBundleUpgradeRetainsKeyIdAndDifferentBundleStaysIsolated() throws {
        let support = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: support) }

        let keychainState = MockKeychainState()
        let oldBundle = "io.actrium.previous"
        let newBundle = "io.actrium.macos"
        let legacyDir = support.appendingPathComponent("ActrRealmIdentities", isDirectory: true)

        // Simulate a pre-upgrade macOS install storing its identity in the shared
        // Application Support/ActrRealmIdentities directory and Legacy Login Keychain.
        let preUpgradeStore = RealmIdentityStore(
            directory: legacyDir,
            service: oldBundle + ".realm-client",
            legacyDirectory: nil,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        let realmA = "alpha@example.com"
        let realmB = "beta@example.com"
        let originalA = try preUpgradeStore.membership(
            realm: realmA, providerId: "provider.example", issuer: "https://issuer.example"
        )
        let originalB = try preUpgradeStore.membership(
            realm: realmB, providerId: "provider.example", issuer: "https://issuer.example"
        )
        let legacyInstallation = try String(
            contentsOf: legacyDir.appendingPathComponent("installation"), encoding: .utf8
        )

        // 1. Same-bundle upgrade adopts the verified legacy installation and retains keyId
        //    for existing realms while migrating the seed to Data Protection Keychain.
        let upgradedSameBundle = RealmIdentityStore(
            supportDirectory: support,
            bundleId: oldBundle,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        let retainedA = try upgradedSameBundle.membership(
            realm: realmA, providerId: "provider.example", issuer: "https://issuer.example"
        )
        let retainedB = try upgradedSameBundle.membership(
            realm: realmB, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(retainedA.keyId() == originalA.keyId())
        #expect(retainedB.keyId() == originalB.keyId())
        let adoptedInstallation = try String(
            contentsOf: support
                .appendingPathComponent(oldBundle)
                .appendingPathComponent("ActrRealmIdentities/installation"),
            encoding: .utf8
        )
        #expect(adoptedInstallation == legacyInstallation)
        #expect(keychainState.protectedCount(service: oldBundle + ".realm-client") == 2)

        // 2. A different bundle ID must NOT adopt the old bundle's installation or collide
        //    with its .identity files.
        let differentBundle = RealmIdentityStore(
            supportDirectory: support,
            bundleId: newBundle,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        let isolatedA = try differentBundle.membership(
            realm: realmA, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(isolatedA.keyId() != originalA.keyId())
        let newInstallation = try String(
            contentsOf: support
                .appendingPathComponent(newBundle)
                .appendingPathComponent("ActrRealmIdentities/installation"),
            encoding: .utf8
        )
        #expect(newInstallation != legacyInstallation)
    }

    @Test func macOSForgetForRejoinFailsClosedWhenProtectedKeyIsInaccessible() throws {
        let support = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: support) }

        let keychainState = MockKeychainState()
        let bundleId = "io.actrium.macos"
        let realm = "protected@example.com"
        let digest = SHA256.hash(data: Data(realm.utf8)).map { String(format: "%02x", $0) }.joined()
        let recordURL = support
            .appendingPathComponent(bundleId)
            .appendingPathComponent("ActrRealmIdentities")
            .appendingPathComponent(digest + ".identity")

        // Signed build creates a Data Protection Keychain identity.
        let signedStore = RealmIdentityStore(
            supportDirectory: support,
            bundleId: bundleId,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        let original = try signedStore.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(FileManager.default.fileExists(atPath: recordURL.path))
        #expect(keychainState.protectedCount(service: bundleId + ".realm-client") == 1)
        #expect(keychainState.legacyCount(service: bundleId + ".realm-client") == 0)

        // Unentitled build with the same bundle ID cannot delete the protected key:
        // forgetForRejoin must fail and preserve the on-disk record.
        let unentitledStore = RealmIdentityStore(
            supportDirectory: support,
            bundleId: bundleId,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        do {
            try unentitledStore.forgetForRejoin(realm: realm)
            Issue.record("forgetForRejoin must fail when protected key cannot be deleted")
        } catch RealmMembershipError.KeyUnavailable { }
        #expect(FileManager.default.fileExists(atPath: recordURL.path))

        // Returning to the signed build sees the untouched identity.
        let afterFailedReset = try signedStore.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(afterFailedReset.keyId() == original.keyId())

        // Signed build can legitimately forget and generate a new identity.
        try signedStore.forgetForRejoin(realm: realm)
        #expect(!FileManager.default.fileExists(atPath: recordURL.path))
        let replacement = try signedStore.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(replacement.keyId() != original.keyId())

        // Legacy-only installation (created without Data Protection entitlement) can still
        // be forgotten cleanly from an unentitled build.
        let legacyBundle = "io.actrium.legacy-only"
        let legacyOnlyStore = RealmIdentityStore(
            supportDirectory: support,
            bundleId: legacyBundle,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        let legacyOriginal = try legacyOnlyStore.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        try legacyOnlyStore.forgetForRejoin(realm: realm)
        let legacyReplacement = try legacyOnlyStore.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(legacyReplacement.keyId() != legacyOriginal.keyId())

        // Migrated identity (legacy-only -> opened with entitled build -> forgetForRejoin
        // from unentitled build) must fail closed and preserve records, even if a legacy
        // copy somehow remained alongside the protected copy.
        let migratedBundle = "io.actrium.migrated"
        let migratedRecordURL = support
            .appendingPathComponent(migratedBundle)
            .appendingPathComponent("ActrRealmIdentities")
            .appendingPathComponent(digest + ".identity")
        let migratedUnentitled = RealmIdentityStore(
            supportDirectory: support,
            bundleId: migratedBundle,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        let migratedOriginal = try migratedUnentitled.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        let migratedEntitled = RealmIdentityStore(
            supportDirectory: support,
            bundleId: migratedBundle,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        let migratedAfterOpen = try migratedEntitled.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(migratedAfterOpen.keyId() == migratedOriginal.keyId())
        #expect(keychainState.protectedCount(service: migratedBundle + ".realm-client") == 1)
        #expect(keychainState.legacyCount(service: migratedBundle + ".realm-client") == 0)

        do {
            try migratedUnentitled.forgetForRejoin(realm: realm)
            Issue.record("forgetForRejoin must fail when a migrated protected key cannot be cleared")
        } catch RealmMembershipError.KeyUnavailable { }
        #expect(FileManager.default.fileExists(atPath: migratedRecordURL.path))
        let migratedStillIntact = try migratedEntitled.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(migratedStillIntact.keyId() == migratedOriginal.keyId())
    }

    @Test func macOSTransientKeychainErrorDuringUpgradeDoesNotBypassLegacyIdentity() throws {
        let support = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: support) }

        let keychainState = MockKeychainState()
        let bundleId = "io.actrium.upgrade-retry"
        let realm = "retry@example.com"
        let legacyDir = support.appendingPathComponent("ActrRealmIdentities", isDirectory: true)
        let newMarker = support
            .appendingPathComponent(bundleId)
            .appendingPathComponent("ActrRealmIdentities/installation")

        // Create a pre-upgrade identity in the shared legacy directory and Legacy Keychain.
        let preUpgrade = RealmIdentityStore(
            directory: legacyDir,
            service: bundleId + ".realm-client",
            legacyDirectory: nil,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        let original = try preUpgrade.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )

        // First upgrade attempt hits a transient Keychain access failure
        // (errSecInteractionNotAllowed): it must fail without writing a fresh
        // installation marker.
        keychainState.setCopyMatchingOverride(errSecInteractionNotAllowed)
        let upgraded = RealmIdentityStore(
            supportDirectory: support,
            bundleId: bundleId,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        do {
            _ = try upgraded.membership(
                realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
            )
            Issue.record("transient Keychain failure must throw")
        } catch RealmMembershipError.KeyUnavailable { }
        #expect(!FileManager.default.fileExists(atPath: newMarker.path))

        // Restoring Keychain access and retrying must adopt the legacy installation
        // and preserve the original keyId.
        keychainState.setCopyMatchingOverride(nil)
        let recovered = try upgraded.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(recovered.keyId() == original.keyId())
        #expect(FileManager.default.fileExists(atPath: newMarker.path))
    }

    @Test func macOSUnreadableLegacyRecordPropagatesErrorAndRecoversOnRetry() throws {
        let support = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let legacyDir = support.appendingPathComponent("ActrRealmIdentities", isDirectory: true)
        let bundleId = "io.actrium.unreadable-retry"
        let realm = "unreadable@example.com"
        let digest = SHA256.hash(data: Data(realm.utf8)).map { String(format: "%02x", $0) }.joined()
        let legacyRecord = legacyDir.appendingPathComponent(digest + ".identity")
        let newMarker = support
            .appendingPathComponent(bundleId)
            .appendingPathComponent("ActrRealmIdentities/installation")
        defer {
            try? FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: legacyRecord.path)
            try? FileManager.default.removeItem(at: support)
        }

        let keychainState = MockKeychainState()
        let preUpgrade = RealmIdentityStore(
            directory: legacyDir,
            service: bundleId + ".realm-client",
            legacyDirectory: nil,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        let original = try preUpgrade.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )

        // Make the legacy .identity record unreadable; upgrade must fail without
        // committing a fresh installation marker.
        try FileManager.default.setAttributes([.posixPermissions: 0o000], ofItemAtPath: legacyRecord.path)
        let upgraded = RealmIdentityStore(
            supportDirectory: support,
            bundleId: bundleId,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        #expect(throws: (any Error).self) {
            _ = try upgraded.membership(
                realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
            )
        }
        #expect(!FileManager.default.fileExists(atPath: newMarker.path))

        // Restoring file permissions and retrying must recover the original keyId.
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: legacyRecord.path)
        let recovered = try upgraded.membership(
            realm: realm, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(recovered.keyId() == original.keyId())
    }

    @Test func macOSMixedBundleLegacyDirectoryDoesNotDeleteOtherBundleRecordOnForget() throws {
        let support = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: support) }

        let keychainState = MockKeychainState()
        let legacyDir = support.appendingPathComponent("ActrRealmIdentities", isDirectory: true)
        let bundleA = "io.actrium.bundle-a"
        let bundleB = "io.actrium.bundle-b"
        let realmAlpha = "alpha@example.com"
        let realmBeta = "beta@example.com"

        // Both bundles previously shared Application Support/ActrRealmIdentities
        // with distinct Keychain services.
        let preA = RealmIdentityStore(
            directory: legacyDir,
            service: bundleA + ".realm-client",
            legacyDirectory: nil,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        let preB = RealmIdentityStore(
            directory: legacyDir,
            service: bundleB + ".realm-client",
            legacyDirectory: nil,
            keychain: keychainState.backend(allowDataProtection: false)
        )
        let originalAlpha = try preA.membership(
            realm: realmAlpha, providerId: "provider.example", issuer: "https://issuer.example"
        )
        let originalBeta = try preB.membership(
            realm: realmBeta, providerId: "provider.example", issuer: "https://issuer.example"
        )

        // Bundle A upgrades using alpha, then calls forgetForRejoin on beta (which
        // belongs to bundle B). Bundle A must NOT remove B's legacy record.
        let upgradedA = RealmIdentityStore(
            supportDirectory: support,
            bundleId: bundleA,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        let retainedAlpha = try upgradedA.membership(
            realm: realmAlpha, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(retainedAlpha.keyId() == originalAlpha.keyId())
        try upgradedA.forgetForRejoin(realm: realmBeta)

        // Bundle B upgrades using beta and must still retain its original keyId.
        let upgradedB = RealmIdentityStore(
            supportDirectory: support,
            bundleId: bundleB,
            keychain: keychainState.backend(allowDataProtection: true)
        )
        let retainedBeta = try upgradedB.membership(
            realm: realmBeta, providerId: "provider.example", issuer: "https://issuer.example"
        )
        #expect(retainedBeta.keyId() == originalBeta.keyId())
    }
    #endif
}

#if os(macOS)
private final class MockKeychainState: @unchecked Sendable {
    private struct Key: Hashable {
        let service: String
        let account: String
    }

    private let lock = NSLock()
    private var protectedItems: [Key: Data] = [:]
    private var legacyItems: [Key: Data] = [:]
    private var copyMatchingOverride: OSStatus?

    func setCopyMatchingOverride(_ status: OSStatus?) {
        lock.lock()
        defer { lock.unlock() }
        copyMatchingOverride = status
    }

    func protectedCount(service: String) -> Int {
        lock.lock()
        defer { lock.unlock() }
        return protectedItems.keys.filter { $0.service == service }.count
    }

    func legacyCount(service: String) -> Int {
        lock.lock()
        defer { lock.unlock() }
        return legacyItems.keys.filter { $0.service == service }.count
    }

    func backend(allowDataProtection: Bool) -> RealmIdentityKeychain {
        RealmIdentityKeychain(
            copyMatching: { [self] query, result in
                lock.lock()
                defer { lock.unlock() }
                if let override = copyMatchingOverride {
                    return override
                }
                guard let dict = query as? [String: Any],
                      let key = extractKey(dict) else { return errSecParam }
                let isProtected = (dict[kSecUseDataProtectionKeychain as String] as? Bool) == true
                if isProtected {
                    guard allowDataProtection else { return errSecMissingEntitlement }
                    guard let data = protectedItems[key] else { return errSecItemNotFound }
                    result?.pointee = data as CFTypeRef
                    return errSecSuccess
                }
                guard let data = legacyItems[key] else { return errSecItemNotFound }
                result?.pointee = data as CFTypeRef
                return errSecSuccess
            },
            addItem: { [self] query, _ in
                lock.lock()
                defer { lock.unlock() }
                guard let dict = query as? [String: Any],
                      let key = extractKey(dict),
                      let data = dict[kSecValueData as String] as? Data else { return errSecParam }
                let isProtected = (dict[kSecUseDataProtectionKeychain as String] as? Bool) == true
                if isProtected {
                    guard allowDataProtection else { return errSecMissingEntitlement }
                    if protectedItems[key] != nil { return errSecDuplicateItem }
                    protectedItems[key] = data
                    return errSecSuccess
                }
                if legacyItems[key] != nil { return errSecDuplicateItem }
                legacyItems[key] = data
                return errSecSuccess
            },
            deleteItem: { [self] query in
                lock.lock()
                defer { lock.unlock() }
                guard let dict = query as? [String: Any],
                      let key = extractKey(dict) else { return errSecParam }
                let dpFlag = dict[kSecUseDataProtectionKeychain as String] as? Bool
                if dpFlag == nil {
                    // Mirror macOS SecItemDelete: omitting kSecUseDataProtectionKeychain
                    // deletes from both Data Protection and Legacy Keychains.
                    var removed = false
                    if allowDataProtection, protectedItems.removeValue(forKey: key) != nil {
                        removed = true
                    }
                    if legacyItems.removeValue(forKey: key) != nil {
                        removed = true
                    }
                    return removed ? errSecSuccess : errSecItemNotFound
                }
                if dpFlag == true {
                    guard allowDataProtection else { return errSecMissingEntitlement }
                    return protectedItems.removeValue(forKey: key) != nil ? errSecSuccess : errSecItemNotFound
                }
                return legacyItems.removeValue(forKey: key) != nil ? errSecSuccess : errSecItemNotFound
            }
        )
    }

    private func extractKey(_ dict: [String: Any]) -> Key? {
        guard let service = dict[kSecAttrService as String] as? String,
              let account = dict[kSecAttrAccount as String] as? String else {
            return nil
        }
        return Key(service: service, account: account)
    }
}
#endif

private final class MembershipWorkload: Workload, @unchecked Sendable {
    func onStart(ctx: Context) async throws {}
    func onReady(ctx: Context) async throws {}
    func onStop(ctx: Context) async throws {}
    func onError(ctx: Context, event: ErrorEvent) async throws {}
    func dispatch(ctx: Context, envelope: RpcEnvelope) async throws -> Data { Data() }
}

private actor RenewalObserver: CredentialObserver {
    private(set) var count = 0
    func onRenewed(ctx: Context, event: CredentialEvent) async { count += 1 }
    func onExpiring(ctx: Context, event: CredentialEvent) async { }
}
