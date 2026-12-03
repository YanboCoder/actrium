import Foundation
import ActriumCore

/// Supplies this installation's local Realm id (`installation_id`) — the
/// single identity for the parser's local-Realm ownership check.
///
/// Generation and validation rules live in the Rust core
/// (`ActriumCore.generateInstallationId` / `validateInstallationId`), so
/// every platform shares one implementation. This provider only owns the
/// platform-specific persistence: read the stored value, re-validate it,
/// generate and persist on first use.
///
/// Persistence is UserDefaults as a working minimum. iOS has no legacy
/// App Support identity to migrate (that was a macOS-only pre-unification
/// shell), so first use always generates a fresh id.
enum InstallationIdProvider {
    static let defaultsKey = "actr.installationId"

    /// In-memory memo: the id is immutable for the process lifetime.
    private static var cached: String?

    /// Return the stable installation id, generating and persisting it on
    /// first use. Every later call returns the same value.
    static func getOrCreate() -> String {
        if let cached {
            return cached
        }
        let id = computeOrCreate()
        cached = id
        return id
    }

    private static func computeOrCreate() -> String {
        let defaults = UserDefaults.standard
        if let existing = defaults.string(forKey: defaultsKey) {
            do {
                try ActriumCore.validateInstallationId(id: existing)
                return existing
            } catch {
                // Corrupt value — fall through and regenerate.
            }
        }

        let id = ActriumCore.generateInstallationId()
        defaults.set(id, forKey: defaultsKey)
        return id
    }

    /// Format check (26 chars, base32 a-z/2-7) mirroring validateInstallationId.
    static func isValid(_ id: String) -> Bool {
        let alphabet = Array("abcdefghijklmnopqrstuvwxyz234567")
        return id.count == 26 && id.allSatisfy(alphabet.contains)
    }
}
