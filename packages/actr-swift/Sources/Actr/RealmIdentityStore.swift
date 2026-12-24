import ActrBindings
import CryptoKit
import Foundation
import Security

internal struct RealmIdentityKeychain: Sendable {
    var copyMatching: @Sendable (CFDictionary, UnsafeMutablePointer<CFTypeRef?>?) -> OSStatus
    var addItem: @Sendable (CFDictionary, UnsafeMutablePointer<CFTypeRef?>?) -> OSStatus
    var deleteItem: @Sendable (CFDictionary) -> OSStatus

    static let system = RealmIdentityKeychain(
        copyMatching: { SecItemCopyMatching($0, $1) },
        addItem: { SecItemAdd($0, $1) },
        deleteItem: { SecItemDelete($0) }
    )
}

/// One identity per installation and Realm. Software Ed25519 is stored in
/// ThisDeviceOnly Keychain items; Secure Enclave's P-256 keys are not substituted
/// for the protocol's Ed25519 keys. Neither keys nor installation markers migrate.
public final class RealmIdentityStore: @unchecked Sendable {
    private static let lock = NSLock()
    private let directory: URL
    private let legacyDirectory: URL?
    private let service: String
    private let keychain: RealmIdentityKeychain

    public convenience init() throws {
        let support = try FileManager.default.url(for: .applicationSupportDirectory,
            in: .userDomainMask, appropriateFor: nil, create: true)
        let bundleId = Bundle.main.bundleIdentifier ?? "io.actrium.sdk"
        self.init(supportDirectory: support, bundleId: bundleId, keychain: .system)
    }

    internal init(
        supportDirectory: URL,
        bundleId: String,
        keychain: RealmIdentityKeychain = .system
    ) {
        #if os(macOS)
        self.directory = supportDirectory
            .appendingPathComponent(bundleId, isDirectory: true)
            .appendingPathComponent("ActrRealmIdentities", isDirectory: true)
        self.legacyDirectory = supportDirectory
            .appendingPathComponent("ActrRealmIdentities", isDirectory: true)
        #else
        self.directory = supportDirectory
            .appendingPathComponent("ActrRealmIdentities", isDirectory: true)
        self.legacyDirectory = nil
        #endif
        self.service = bundleId + ".realm-client"
        self.keychain = keychain
    }

    // Tests use isolated installation sandboxes and Keychain namespaces.
    internal init(
        directory: URL,
        service: String,
        legacyDirectory: URL? = nil,
        keychain: RealmIdentityKeychain = .system
    ) {
        self.directory = directory
        self.legacyDirectory = legacyDirectory
        self.service = service
        self.keychain = keychain
    }

    private func readInstallationMarker(in dir: URL) throws -> String? {
        let marker = dir.appendingPathComponent("installation")
        guard FileManager.default.fileExists(atPath: marker.path) else { return nil }
        let stored = try String(contentsOf: marker, encoding: .utf8)
        guard let id = UUID(uuidString: stored) else { throw RealmMembershipError.KeyUnavailable }
        return id.uuidString
    }

    private func adoptLegacyInstallationIfVerified() throws -> String? {
        #if os(macOS)
        guard let legacyDirectory,
              FileManager.default.fileExists(atPath: legacyDirectory.path),
              let legacyInstallation = try readInstallationMarker(in: legacyDirectory) else {
            return nil
        }
        let entries = try FileManager.default.contentsOfDirectory(
            at: legacyDirectory,
            includingPropertiesForKeys: nil,
            options: [.skipsHiddenFiles]
        )
        for entry in entries where entry.pathExtension == "identity" {
            let digest = entry.deletingPathExtension().lastPathComponent
            guard digest.count == 64 else {
                continue
            }
            let expectedPublicKey = try Data(contentsOf: entry)
            guard expectedPublicKey.count == 32 else {
                continue
            }
            guard var seed = try readRawSeedForVerification(installation: legacyInstallation, digest: digest) else {
                continue
            }
            defer { seed.resetBytes(in: seed.startIndex..<seed.endIndex) }
            if let derived = try? Curve25519.Signing.PrivateKey(rawRepresentation: seed).publicKey.rawRepresentation,
               derived == expectedPublicKey {
                return legacyInstallation
            }
        }
        #endif
        return nil
    }

    private func readRawSeedForVerification(installation: String, digest: String) throws -> Data? {
        let (status, data) = readItem(account: installation + "." + digest, useDataProtection: true)
        switch status {
        case errSecSuccess:
            return try validateSeed(data)
        case errSecItemNotFound, errSecMissingEntitlement:
            let (legacyStatus, legacyData) = readItem(account: installation + "." + digest, useDataProtection: false)
            switch legacyStatus {
            case errSecSuccess:
                return try validateSeed(legacyData)
            case errSecItemNotFound:
                return nil
            default:
                throw RealmMembershipError.KeyUnavailable
            }
        default:
            throw RealmMembershipError.KeyUnavailable
        }
    }

    private func locked<T>(_ body: (String) throws -> T) throws -> T {
        Self.lock.lock()
        defer { Self.lock.unlock() }
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        var directory = directory
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try directory.setResourceValues(values)
        let marker = directory.appendingPathComponent("installation")
        let installation: String
        if let existing = try readInstallationMarker(in: directory) {
            installation = existing
        } else {
            installation = try adoptLegacyInstallationIfVerified() ?? UUID().uuidString
            try Data(installation.utf8).write(to: marker, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
            var marker = marker
            try marker.setResourceValues(values)
        }
        return try body(installation)
    }

    private func realmDigest(_ realm: String) -> String {
        SHA256.hash(data: Data(realm.utf8)).map { String(format: "%02x", $0) }.joined()
    }

    private func record(_ realm: String) -> URL {
        directory.appendingPathComponent(realmDigest(realm) + ".identity")
    }

    private func protectedMarker(_ realm: String) -> URL {
        directory.appendingPathComponent(realmDigest(realm) + ".protected")
    }

    private func markProtected(_ realm: String) {
        #if os(macOS)
        let marker = protectedMarker(realm)
        if !FileManager.default.fileExists(atPath: marker.path) {
            try? Data().write(to: marker, options: .atomic)
        }
        #endif
    }

    private func legacyRecord(_ realm: String) -> URL? {
        legacyDirectory?.appendingPathComponent(realmDigest(realm) + ".identity")
    }

    private func query(account: String, useDataProtection: Bool) -> [String: Any] {
        var attributes: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecAttrSynchronizable as String: false,
        ]
        #if os(macOS)
        // Always set kSecUseDataProtectionKeychain explicitly: on macOS,
        // omitting it in SecItemDelete targets BOTH the Data Protection
        // Keychain (secd) and the Legacy Login Keychain, which would delete
        // a freshly migrated protected key when cleaning up the legacy copy.
        attributes[kSecUseDataProtectionKeychain as String] = useDataProtection
        #endif
        return attributes
    }

    private func query(_ installation: String, _ realm: String, useDataProtection: Bool) -> [String: Any] {
        query(account: installation + "." + realmDigest(realm), useDataProtection: useDataProtection)
    }

    private func readItem(account: String, useDataProtection: Bool) -> (OSStatus, Data?) {
        var request = query(account: account, useDataProtection: useDataProtection)
        request[kSecReturnData as String] = true
        request[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        let status = keychain.copyMatching(request as CFDictionary, &result)
        return (status, result as? Data)
    }

    private func readItem(_ installation: String, _ realm: String, useDataProtection: Bool) -> (OSStatus, Data?) {
        readItem(account: installation + "." + realmDigest(realm), useDataProtection: useDataProtection)
    }

    private func addItem(_ seed: Data, _ installation: String, _ realm: String, useDataProtection: Bool) -> OSStatus {
        var attributes = query(installation, realm, useDataProtection: useDataProtection)
        attributes[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        attributes[kSecValueData as String] = seed
        return keychain.addItem(attributes as CFDictionary, nil)
    }

    private func validateSeed(_ data: Data?) throws -> Data {
        guard let data, data.count == 32 else {
            throw RealmMembershipError.KeyUnavailable
        }
        return data
    }

    private func read(_ installation: String, _ realm: String) throws -> Data? {
        #if os(macOS)
        // Prefer the Data Protection Keychain so signed builds do not trigger
        // Legacy Login Keychain password prompts when the code signature changes.
        let (status, data) = readItem(installation, realm, useDataProtection: true)
        switch status {
        case errSecSuccess:
            let seed = try validateSeed(data)
            markProtected(realm)
            return seed
        case errSecItemNotFound:
            let (legacyStatus, legacyData) = readItem(installation, realm, useDataProtection: false)
            switch legacyStatus {
            case errSecSuccess:
                let seed = try validateSeed(legacyData)
                let migrateStatus = addItem(seed, installation, realm, useDataProtection: true)
                switch migrateStatus {
                case errSecSuccess:
                    markProtected(realm)
                    _ = keychain.deleteItem(query(installation, realm, useDataProtection: false) as CFDictionary)
                    return seed
                case errSecDuplicateItem:
                    let (protectedStatus, protectedData) = readItem(installation, realm, useDataProtection: true)
                    guard protectedStatus == errSecSuccess,
                          let protectedSeed = try? validateSeed(protectedData),
                          protectedSeed == seed else {
                        throw RealmMembershipError.KeyUnavailable
                    }
                    markProtected(realm)
                    _ = keychain.deleteItem(query(installation, realm, useDataProtection: false) as CFDictionary)
                    return seed
                case errSecMissingEntitlement:
                    return seed
                default:
                    throw RealmMembershipError.KeyUnavailable
                }
            case errSecItemNotFound:
                return nil
            default:
                throw RealmMembershipError.KeyUnavailable
            }
        case errSecMissingEntitlement:
            let (legacyStatus, legacyData) = readItem(installation, realm, useDataProtection: false)
            switch legacyStatus {
            case errSecSuccess:
                return try validateSeed(legacyData)
            case errSecItemNotFound:
                return nil
            default:
                throw RealmMembershipError.KeyUnavailable
            }
        default:
            throw RealmMembershipError.KeyUnavailable
        }
        #else
        let (status, data) = readItem(installation, realm, useDataProtection: true)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else {
            throw RealmMembershipError.KeyUnavailable
        }
        return try validateSeed(data)
        #endif
    }

    private func add(_ seed: Data, _ installation: String, _ realm: String) throws {
        let status = addItem(seed, installation, realm, useDataProtection: true)
        switch status {
        case errSecSuccess, errSecDuplicateItem:
            markProtected(realm)
            return
        #if os(macOS)
        case errSecMissingEntitlement:
            let legacyStatus = addItem(seed, installation, realm, useDataProtection: false)
            guard legacyStatus == errSecSuccess || legacyStatus == errSecDuplicateItem else {
                throw RealmMembershipError.KeyUnavailable
            }
        #endif
        default:
            throw RealmMembershipError.KeyUnavailable
        }
    }

    /// Persist before exchanging an invite. Errors never replace an existing key.
    public func membership(
        realm: String, providerId: String, issuer: String,
        allowInsecureDevelopment: Bool = false
    ) throws -> ActrBindings.RealmMembership {
        let publicKey = try locked { installation -> Data in
            let legacyMatchesInstallation = legacyDirectory.flatMap { try? readInstallationMarker(in: $0) } == installation
            let adoptedLegacyRecord = legacyMatchesInstallation ? legacyRecord(realm) : nil
            let hadExistingSeed = try read(installation, realm) != nil
            if !hadExistingSeed {
                guard !FileManager.default.fileExists(atPath: record(realm).path) else {
                    throw RealmMembershipError.KeyUnavailable
                }
                let key = Curve25519.Signing.PrivateKey()
                try add(key.rawRepresentation, installation, realm)
            }
            guard var seed = try read(installation, realm) else { throw RealmMembershipError.KeyUnavailable }
            defer { seed.resetBytes(in: seed.startIndex..<seed.endIndex) }
            let key = try Curve25519.Signing.PrivateKey(rawRepresentation: seed).publicKey.rawRepresentation
            if FileManager.default.fileExists(atPath: record(realm).path) {
                guard try Data(contentsOf: record(realm)) == key else { throw RealmMembershipError.KeyUnavailable }
            } else {
                if hadExistingSeed,
                   let adoptedLegacyRecord,
                   FileManager.default.fileExists(atPath: adoptedLegacyRecord.path) {
                    guard try Data(contentsOf: adoptedLegacyRecord) == key else {
                        throw RealmMembershipError.KeyUnavailable
                    }
                }
                try key.write(to: record(realm), options: .atomic)
            }
            return key
        }
        return try ActrBindings.RealmMembership(realm: realm, providerId: providerId, issuer: issuer,
            signer: Signer(store: self, realm: realm, key: publicKey),
            allowInsecureDevelopment: allowInsecureDevelopment)
    }

    /// Explicit rejoin after stopping Hosts. The server's old client must still
    /// be revoked by its owner; resetting local storage is not server revocation.
    public func forgetForRejoin(realm: String) throws {
        try locked { installation in
            let status = keychain.deleteItem(query(installation, realm, useDataProtection: true) as CFDictionary)
            #if os(macOS)
            guard status == errSecSuccess || status == errSecItemNotFound || status == errSecMissingEntitlement else {
                throw RealmMembershipError.KeyUnavailable
            }
            let recordExists = FileManager.default.fileExists(atPath: record(realm).path)
            let protectedMarkerURL: URL? = protectedMarker(realm)
            let protectedMarkerExists = protectedMarkerURL.map { FileManager.default.fileExists(atPath: $0.path) } ?? false
            let legacyMatchesInstallation = legacyDirectory.flatMap { try? readInstallationMarker(in: $0) } == installation
            let legacyRecordURL = legacyMatchesInstallation ? legacyRecord(realm) : nil
            let legacyRecordExists = legacyRecordURL.map { FileManager.default.fileExists(atPath: $0.path) } ?? false
            // If this identity is known to have a Data Protection Keychain copy and
            // we cannot access Data Protection Keychain, fail before touching any
            // legacy copy or on-disk record.
            if status == errSecMissingEntitlement && protectedMarkerExists {
                throw RealmMembershipError.KeyUnavailable
            }
            let legacyStatus = keychain.deleteItem(query(installation, realm, useDataProtection: false) as CFDictionary)
            guard legacyStatus == errSecSuccess || legacyStatus == errSecItemNotFound else {
                throw RealmMembershipError.KeyUnavailable
            }
            // If Data Protection Keychain is inaccessible and no legacy item was
            // deleted, deletion cannot be established — preserve any on-disk record
            // and fail rather than letting a signed build later resurrect the key.
            if status == errSecMissingEntitlement && legacyStatus == errSecItemNotFound && recordExists {
                throw RealmMembershipError.KeyUnavailable
            }
            // Only remove a shared legacy record when this bundle actually deleted
            // a Keychain item for this realm, proving per-realm ownership.
            let deletedOwnedKey = (status == errSecSuccess || legacyStatus == errSecSuccess)
            #else
            guard status == errSecSuccess || status == errSecItemNotFound else {
                throw RealmMembershipError.KeyUnavailable
            }
            let recordExists = FileManager.default.fileExists(atPath: record(realm).path)
            let protectedMarkerURL: URL? = nil
            let protectedMarkerExists = false
            let legacyRecordURL: URL? = nil
            let legacyRecordExists = false
            let deletedOwnedKey = false
            #endif
            if recordExists {
                try FileManager.default.removeItem(at: record(realm))
            }
            if let protectedMarkerURL, protectedMarkerExists {
                try FileManager.default.removeItem(at: protectedMarkerURL)
            }
            if deletedOwnedKey, let legacyRecordURL, legacyRecordExists {
                try FileManager.default.removeItem(at: legacyRecordURL)
            }
        }
    }

    private final class Signer: RealmClientSigner, @unchecked Sendable {
        let store: RealmIdentityStore
        let realm: String
        let key: Data
        init(store: RealmIdentityStore, realm: String, key: Data) {
            self.store = store; self.realm = realm; self.key = key
        }
        func publicKey() throws -> Data { key }
        func sign(payload: Data) throws -> Data {
            try store.locked { installation in
                guard var seed = try store.read(installation, realm) else { throw RealmMembershipError.KeyUnavailable }
                defer { seed.resetBytes(in: seed.startIndex..<seed.endIndex) }
                let signer = try Curve25519.Signing.PrivateKey(rawRepresentation: seed)
                guard signer.publicKey.rawRepresentation == key else { throw RealmMembershipError.KeyUnavailable }
                return try signer.signature(for: payload)
            }
        }
    }
}
