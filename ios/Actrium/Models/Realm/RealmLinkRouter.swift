import Foundation

/// Where a submitted address should go when it names a Realm.
enum RealmRoute: Equatable {
    /// A bare `ri_…` invite code: resolve the Realm address from the invite
    /// itself, then run the Realm flow with the code as the invite.
    case invite(String)
    /// An `actr://` address (any casing): run the Realm flow; the link may
    /// carry an invite in its `args` parameter.
    case address(String)
}

/// Splits Realm-bound input off the address bar before any URL/search
/// resolution, mirroring the head of the macOS `navigateCurrentTab`.
enum RealmLinkRouter {
    /// Returns the Realm route for `input`, or nil when the input is an
    /// ordinary address (web URL, search text, local path, …).
    static func route(_ input: String) -> RealmRoute? {
        let trimmed = input.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("ri_") { return .invite(trimmed) }
        if trimmed.lowercased().hasPrefix("actr://") { return .address(trimmed) }
        return nil
    }
}
