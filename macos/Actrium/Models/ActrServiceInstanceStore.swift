import Foundation
import Actr

/// Link-time proof that the ActrBindings runtime chain (actr-ffi → ActrBindings)
/// is wired into the macOS app target alongside ActriumCore (15-B B5, two FFI chains).
///
/// Resolved 2026-11-11: the two chains now coexist by shipping libactr as a
/// **dynamic** library (ActrFFI.framework, cdylib) while ActriumCore stays
/// static — two rustc staticlibs still cannot share one Mach-O, but a dylib
/// has no static symbol collision with it.
@MainActor
enum ActrBindingsAvailability {
    static var actrNodeType: ActrNode.Type { ActrNode.self }
}

// MARK: - Instance address (04 §2 local realm form)

/// Local realm instance address form: `actr://<installation-id>.actr.alt/<realm-id>`.
/// The installation id comes from the unified provider
/// (`InstallationIdProvider.getOrCreate`), the same identity the parser uses
/// for its local-Realm ownership check.
enum ActrInstanceAddress {
    static func instanceURL(actrId: String) -> URL? {
        let install = InstallationIdProvider.getOrCreate()
        // Short, shareable label derived from the persistent ActrId.
        let short = String(actrId.suffix(12))
        return URL(string: "actr://\(install).actr.alt/\(short)")
    }

    static func isLocalInstanceURL(_ url: URL) -> Bool {
        url.scheme?.lowercased() == "actr" && url.host?.lowercased().hasSuffix(".actr.alt") == true
    }
}

// MARK: - Instance creation confirm payload (15-B B6)

/// Package import awaiting the user's instance-creation confirmation.
/// Drives the confirm sheet; on confirm → serviceCreate → URI replace.
struct PendingInstanceCreation: Identifiable {
    let id = UUID()
    let tabId: UUID
    let packageTitle: String
    let packagePath: String
    let packageDigest: String
    let displayName: String?
    let permissions: [String]

    var digestShort: String { String(packageDigest.prefix(12)) }
    var proposedInstanceURL: URL? { ActrInstanceAddress.instanceURL(actrId: "") }
}

/// Result of serviceCreate / serviceRecover (subset of the IF-1 ServiceHandle shape).
struct ActrServiceHandle {
    /// Persistent instance identity; survives restarts (B7 recover matches it).
    let actrId: String
    let packageDigest: String
    let displayName: String?
}

/// Errors aligned with the stable codes of 04 §7 / 12 §10.
enum ActrServiceInstanceError: LocalizedError {
    case idempotencyConflict
    case instanceNotFound(actrId: String)
    case digestMismatch(expected: String, actual: String)

    var errorDescription: String? {
        switch self {
        case .idempotencyConflict:
            return "Create request conflict (IDEMPOTENCY_CONFLICT)"
        case .instanceNotFound(let actrId):
            return "Instance not found (SERVICE_NOT_FOUND): \(actrId)"
        case .digestMismatch(let expected, let actual):
            return "Package digest mismatch (PACKAGE_DIGEST_MISMATCH): expected \(expected.prefix(12))…, actual \(actual.prefix(12))…"
        }
    }
}

/// Host-side service-instance operations consumed by the shell (15-B B6/B7).
/// Signature mirrors A's actr-ffi surface (plan 15 IF-1) so switching to
/// the real FFI backend is a one-line change for the shell.
protocol ActrServiceInstanceProviding: Sendable {
    /// Creates a local Realm instance for a cached, verified package.
    /// Same idempotency key retried within a create returns the same instance.
    func serviceCreate(
        packagePath: String,
        packageDigest: String,
        displayName: String?,
        idempotencyKey: String
    ) async throws -> ActrServiceHandle

    /// Rebinds a persisted ActrId after restart; digest must match the
    /// package the instance was created from.
    func serviceRecover(actrId: String, expectedPackageDigest: String) async throws -> ActrServiceHandle

    /// Resolves the persistent ActrId behind an instance address label
    /// (actr://<installation>.actr.alt/<label>) — restart restore (15-B B7).
    func resolveActrId(byAddressLabel label: String) -> String?

    /// Package digest the instance was created from (recover's expected digest).
    func knownDigest(actrId: String) -> String?
}

/// Prototype mock (15 §5: the mock ActrId skeleton is the mainline; the
/// interface matches the real ID exactly).
/// Local persistent ActrIds with create/recover semantics; A's actr-ffi
/// skeleton replaces this class when delivered (shell code unchanged).
final class MockActrServiceInstanceStore: ActrServiceInstanceProviding {
    private static let processStore = MockActrServiceInstanceStore()
    @TaskLocal static var sharedOverrideForTesting: MockActrServiceInstanceStore?

    static var shared: MockActrServiceInstanceStore {
        sharedOverrideForTesting ?? processStore
    }

    struct InstanceRecord: Codable {
        var actrId: String
        var packageDigest: String
        var packagePath: String
        var displayName: String?
        var createdAtUnix: Double
    }

    struct Store: Codable {
        var instances: [InstanceRecord] = []
        var pendingCreates: [String: String] = [:]  // idempotencyKey → actrId
    }

    private let storeURL: URL
    private let queue = DispatchQueue(label: "actrium.actr.service-instances")
    private var store: Store

    init(storeURL: URL? = nil) {
        if let storeURL {
            self.storeURL = storeURL
        } else {
            let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            self.storeURL = (support ?? FileManager.default.temporaryDirectory)
                .appendingPathComponent("Actrium", isDirectory: true)
                .appendingPathComponent("service-instances.json", isDirectory: false)
        }
        if let data = try? Data(contentsOf: self.storeURL),
           let decoded = try? JSONDecoder().decode(Store.self, from: data) {
            store = decoded
        } else {
            store = Store()
        }
    }

    func serviceCreate(
        packagePath: String,
        packageDigest: String,
        displayName: String?,
        idempotencyKey: String
    ) async throws -> ActrServiceHandle {
        try queue.sync {
            // Idempotent retry returns the same instance (15 §5).
            if let actrId = store.pendingCreates[idempotencyKey],
               let record = store.instances.first(where: { $0.actrId == actrId }) {
                return ActrServiceHandle(
                    actrId: record.actrId,
                    packageDigest: record.packageDigest,
                    displayName: record.displayName
                )
            }

            let actrId = "actr-local-\(UUID().uuidString.lowercased())"
            let record = InstanceRecord(
                actrId: actrId,
                packageDigest: packageDigest,
                packagePath: packagePath,
                displayName: displayName,
                createdAtUnix: Date().timeIntervalSince1970
            )
            store.instances.append(record)
            store.pendingCreates[idempotencyKey] = actrId
            save()
            return ActrServiceHandle(
                actrId: actrId,
                packageDigest: packageDigest,
                displayName: displayName
            )
        }
    }

    func serviceRecover(actrId: String, expectedPackageDigest: String) async throws -> ActrServiceHandle {
        try queue.sync {
            guard let record = store.instances.first(where: { $0.actrId == actrId }) else {
                throw ActrServiceInstanceError.instanceNotFound(actrId: actrId)
            }
            guard record.packageDigest == expectedPackageDigest else {
                throw ActrServiceInstanceError.digestMismatch(
                    expected: expectedPackageDigest,
                    actual: record.packageDigest
                )
            }
            return ActrServiceHandle(
                actrId: record.actrId,
                packageDigest: record.packageDigest,
                displayName: record.displayName
            )
        }
    }

    func resolveActrId(byAddressLabel label: String) -> String? {
        queue.sync {
            // Instance addresses embed the ActrId tail as the label
            // (ActrInstanceAddress.instanceURL).
            store.instances.first(where: { $0.actrId.suffix(12) == label })?.actrId
        }
    }

    func knownDigest(actrId: String) -> String? {
        queue.sync {
            store.instances.first(where: { $0.actrId == actrId })?.packageDigest
        }
    }

    private func save() {
        try? FileManager.default.createDirectory(
            at: storeURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        if let data = try? JSONEncoder().encode(store) {
            try? data.write(to: storeURL, options: .atomic)
        }
    }
}
