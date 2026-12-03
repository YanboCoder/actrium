import Foundation

/// Synthesized capability snapshot for Realm fronts on iOS.
///
/// The macOS shell reads grants from the CapabilityPermissionStore database;
/// iOS has no permission store (a deliberate scope cut), so the snapshot
/// carries an empty grant table. That is safe for the console guest: its
/// declared capabilities (`service.call` / `service.on`) are `requiresGrant:
/// 'none'`, which the JS capability model short-circuits before consulting
/// grants. A future front declaring a grant-gated capability will be denied
/// by that same model — the intended behavior until a permission store lands.
enum RealmCapabilitySnapshot {
    /// Same wire shape as the macOS `CapabilityPermissionStore.snapshotJSON`
    /// (schemaVersion 1); only the grant table is fixed empty.
    static func makeJSON(
        appId: String?,
        version: String?,
        declaredCapabilities: [String]
    ) -> String? {
        let trimmedAppId = appId?.trimmingCharacters(in: .whitespacesAndNewlines)
        let subjectAppId = (trimmedAppId?.isEmpty == false) ? trimmedAppId! : "realm"
        let subjectParts = subjectAppId.split(separator: "/", maxSplits: 1).map(String.init)
        let snapshot: [String: Any] = [
            "schemaVersion": 1,
            "revision": 1,
            "subject": [
                "publisher": subjectParts.count > 1 ? subjectParts[0] : "local",
                "program": subjectParts.count > 1 ? subjectParts[1] : subjectAppId,
                "majorVersion": majorVersion(version),
                "packageDigest": ""
            ],
            "audience": "third_party",
            "declaredCapabilities": declaredCapabilities,
            "grants": [String: String](),
            "platform": [String: String](),
            "session": [
                "generation": 1,
                "state": "active",
                "allowedCapabilities": declaredCapabilities
            ]
        ]
        guard JSONSerialization.isValidJSONObject(snapshot),
              let data = try? JSONSerialization.data(withJSONObject: snapshot, options: [.sortedKeys])
        else { return nil }
        return String(data: data, encoding: .utf8)
    }

    private static func majorVersion(_ version: String?) -> Int {
        guard let value = version?.split(separator: ".").first, let major = Int(value) else { return 1 }
        return major
    }
}
