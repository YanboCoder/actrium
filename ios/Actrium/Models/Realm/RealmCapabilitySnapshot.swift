import Foundation

/// Synthesized capability snapshot for Realm fronts on iOS.
///
/// Unlike the macOS permission store, iOS keeps only in-memory session grants.
/// The caller supplies the current tab's grants and the store's global revision.
enum RealmCapabilitySnapshot {
    /// Same wire shape as the macOS `CapabilityPermissionStore.snapshotJSON`
    /// (schemaVersion 1).
    static func makeJSON(
        appId: String?,
        version: String?,
        declaredCapabilities: [String],
        grants: [String: String],
        revision: Int
    ) -> String? {
        let trimmedAppId = appId?.trimmingCharacters(in: .whitespacesAndNewlines)
        let subjectAppId = (trimmedAppId?.isEmpty == false) ? trimmedAppId! : "realm"
        let subjectParts = subjectAppId.split(separator: "/", maxSplits: 1).map(String.init)
        let declaredGrants = grants.filter { capability, _ in
            declaredCapabilities.contains { declaration in
                capability == declaration || capability.hasPrefix(declaration + ".")
            }
        }
        let snapshot: [String: Any] = [
            "schemaVersion": 1,
            "revision": revision,
            "subject": [
                "publisher": subjectParts.count > 1 ? subjectParts[0] : "local",
                "program": subjectParts.count > 1 ? subjectParts[1] : subjectAppId,
                "majorVersion": majorVersion(version),
                "packageDigest": ""
            ],
            "audience": "third_party",
            "declaredCapabilities": declaredCapabilities,
            "grants": declaredGrants,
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
