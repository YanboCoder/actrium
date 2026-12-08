import Foundation
import Security

nonisolated enum GuestStorageKeyError: LocalizedError, Equatable {
    case missing
    case unavailable(OSStatus)
    case generationFailed(OSStatus)

    var errorDescription: String? {
        switch self {
        case .missing:
            "The saved local storage key is missing from Keychain."
        case .unavailable(errSecInteractionNotAllowed), .unavailable(errSecAuthFailed), .unavailable(errSecUserCanceled):
            "Local storage could not access Keychain. Unlock Keychain or authorize access and try again."
        case .unavailable:
            "Keychain is unavailable for local storage."
        case .generationFailed:
            "A local storage key could not be generated."
        }
    }
}

nonisolated protocol GuestStorageKeychain: Sendable {
    func key(for account: String) throws -> Data?
    func add(_ key: Data, for account: String) throws -> Bool
}

nonisolated struct SystemGuestStorageKeychain: GuestStorageKeychain {
    private func query(account: String) -> [String: Any] {
        // The login Keychain grants the creating Host access through its code signature.
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "io.actrium.guest-storage",
            kSecAttrAccount as String: account,
        ]
    }

    func key(for account: String) throws -> Data? {
        var attributes = query(account: account)
        attributes[kSecReturnData as String] = true
        attributes[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        let status = SecItemCopyMatching(attributes as CFDictionary, &result)
        switch status {
        case errSecSuccess:
            guard let key = result as? Data, key.count == 32 else {
                throw GuestStorageKeyError.unavailable(errSecDecode)
            }
            return key
        case errSecItemNotFound:
            return nil
        default:
            throw GuestStorageKeyError.unavailable(status)
        }
    }

    func add(_ key: Data, for account: String) throws -> Bool {
        var attributes = query(account: account)
        attributes[kSecValueData as String] = key
        switch SecItemAdd(attributes as CFDictionary, nil) {
        case errSecSuccess: return true
        case errSecDuplicateItem: return false
        case let status: throw GuestStorageKeyError.unavailable(status)
        }
    }
}
