import Foundation
import ActriumCore

private let actrManifestLogger = AppLogger.viewModel

struct ActrPackageManifestInfo {
    let name: String?
    let version: String?
    let description: String?
    let appId: String?
    let verifiedSigningKey: Data?
    let icon: String?
    let contractName: String?
    let contractVersion: Int?
    let permissions: [String]
    let leftPanelDefaultVisible: Bool
    let rightPanelDefaultVisible: Bool
    let leftPanelScript: String?
    let rightPanelScript: String?
    let unifiedScript: String?
    let capabilityManifestJSON: String?
    let systemAppType: SystemTabType?
    let themeColor: String?

    func storageOrigin(devDirectory: URL?, applicationTemplateId: String? = nil) -> String? {
        if let appId, let verifiedSigningKey, let origin = Self.signedStorageOrigin(
            appId: appId, signingKey: verifiedSigningKey, applicationTemplateId: applicationTemplateId
        ) {
            return origin
        }
        return devDirectory.map { "dev:\($0.resolvingSymlinksInPath().standardizedFileURL.path)" }
    }

    static func signedStorageOrigin(
        appId: String, signingKey: Data, applicationTemplateId: String? = nil
    ) -> String? {
        // The signed storage principal uses the program name without its package version.
        guard let version = appId.lastIndex(of: "@") else { return nil }
        let principal = "signed:\(signingKey.base64EncodedString()):\(appId[..<version])"
        return applicationTemplateId.map { "\(principal):\($0)" } ?? principal
    }
}

enum ActrPackageManifestReader {
    /// - Parameter requireSignature: verify manifest.sig (Ed25519) before reading.
    ///   Set for package archives (15-B B3); local dev directories are explicitly
    ///   trusted and pass false.
    /// - Parameter additionalTrustedKeys: raw 32-byte Ed25519 public keys to
    ///   verify against in addition to the trust-store keys (e.g. the publisher
    ///   keys authenticated by the discovery funnel).
    static func read(
        fromRoot root: URL,
        requireSignature: Bool = false,
        additionalTrustedKeys: [Data] = []
    ) throws -> ActrPackageManifestInfo {
        let signingKey: Data?
        if requireSignature {
            var trustedKeys = ActrPackageTrustStore.trustedKeys().map(\.publicKey)
            trustedKeys.append(contentsOf: additionalTrustedKeys)
            if !trustedKeys.isEmpty {
                actrManifestLogger.notice(
                    "[ActrPackageManifestReader] verifying signature with \(trustedKeys.count) trusted key(s)"
                )
            }
            do {
                signingKey = try AppleActrPackageManifestReader.verifyManifestSignature(
                    fromRoot: root,
                    trustedKeys: trustedKeys
                )
            } catch let error as AppleActrPackageSignatureError {
                actrManifestLogger.error(
                    "[ActrPackageManifestReader] \(error.stableCode): \(error.localizedDescription)"
                )
                throw error
            }
        } else {
            signingKey = nil
        }
        let manifest = try AppleActrPackageManifestReader.read(fromRoot: root)
        logManifest(manifest)
        return ActrPackageManifestInfo(
            name: manifest.name,
            version: manifest.version,
            description: manifest.description,
            appId: manifest.appId,
            verifiedSigningKey: signingKey,
            icon: manifest.icon,
            contractName: manifest.contractName,
            contractVersion: manifest.contractVersion,
            permissions: manifest.permissions,
            leftPanelDefaultVisible: manifest.leftPanelDefaultVisible,
            rightPanelDefaultVisible: manifest.rightPanelDefaultVisible,
            leftPanelScript: manifest.leftPanelScript,
            rightPanelScript: manifest.rightPanelScript,
            unifiedScript: manifest.unifiedScript,
            capabilityManifestJSON: manifest.capabilityManifestJSON,
            systemAppType: manifest.systemAppType.flatMap(SystemTabType.init(rawValue:)),
            themeColor: manifest.themeColor
        )
    }

    private static func logManifest(_ manifest: AppleActrPackageManifestInfo) {
        if let color = manifest.themeColor {
            actrManifestLogger.notice("[ActrPackageManifestReader] theme color: \(color)")
        }
        if let contractName = manifest.contractName,
           let contractVersion = manifest.contractVersion {
            actrManifestLogger.notice("[ActrPackageManifestReader] workload contract: \(contractName)@v\(contractVersion)")
        }
        if !manifest.permissions.isEmpty {
            actrManifestLogger.debug("[ActrPackageManifestReader] capabilities: \(manifest.permissions.joined(separator: ", "))")
        }
        actrManifestLogger.notice("[ActrPackageManifestReader] payload integrity verified: \(manifest.integrityFileCount) files, \(manifest.integrityAlgorithm)")
    }
}
