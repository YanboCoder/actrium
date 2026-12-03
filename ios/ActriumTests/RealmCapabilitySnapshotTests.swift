import Foundation
import XCTest
@testable import Actrium

/// The synthesized capability snapshot stands in for the macOS permission
/// store: the wire shape must match schemaVersion 1 exactly, with an empty
/// grant table and an active session, so the JS capability model can
/// short-circuit `requiresGrant: 'none'` capabilities.
final class RealmCapabilitySnapshotTests: XCTestCase {
    private func decode(_ json: String) throws -> [String: Any] {
        let object = try JSONSerialization.jsonObject(with: Data(json.utf8))
        return try XCTUnwrap(object as? [String: Any])
    }

    func testSnapshotCarriesTheSchemaVersion1Shape() throws {
        let json = try XCTUnwrap(RealmCapabilitySnapshot.makeJSON(
            appId: "acme/console", version: "2.3.1", declaredCapabilities: ["service.call", "service.on"]
        ))
        let snapshot = try decode(json)

        XCTAssertEqual(snapshot["schemaVersion"] as? Int, 1)
        XCTAssertEqual(snapshot["revision"] as? Int, 1)
        XCTAssertEqual(snapshot["audience"] as? String, "third_party")
        XCTAssertEqual(snapshot["declaredCapabilities"] as? [String], ["service.call", "service.on"])
        XCTAssertEqual((snapshot["grants"] as? [String: String])?.count, 0)
        XCTAssertEqual((snapshot["platform"] as? [String: String])?.count, 0)

        let subject = try XCTUnwrap(snapshot["subject"] as? [String: Any])
        XCTAssertEqual(subject["publisher"] as? String, "acme")
        XCTAssertEqual(subject["program"] as? String, "console")
        XCTAssertEqual(subject["majorVersion"] as? Int, 2)
        XCTAssertEqual(subject["packageDigest"] as? String, "")

        let session = try XCTUnwrap(snapshot["session"] as? [String: Any])
        XCTAssertEqual(session["generation"] as? Int, 1)
        XCTAssertEqual(session["state"] as? String, "active")
        XCTAssertEqual(session["allowedCapabilities"] as? [String], ["service.call", "service.on"])
    }

    func testMissingAppIdFallsBackToTheRealmSubject() throws {
        let json = try XCTUnwrap(RealmCapabilitySnapshot.makeJSON(
            appId: nil, version: nil, declaredCapabilities: []
        ))
        let subject = try XCTUnwrap(decode(json)["subject"] as? [String: Any])
        XCTAssertEqual(subject["publisher"] as? String, "local")
        XCTAssertEqual(subject["program"] as? String, "realm")
        XCTAssertEqual(subject["majorVersion"] as? Int, 1)
    }
}

/// `requireSignature: true` must fail closed before any package byte is
/// trusted: a package without manifest.sig is rejected up front.
final class ActrPackageManifestSignatureTests: XCTestCase {
    private var root: URL!

    override func setUpWithError() throws {
        root = FileManager.default.temporaryDirectory
            .appendingPathComponent("manifest-signature-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: root)
    }

    func testUnsignedPackageIsRejectedWhenSignatureIsRequired() throws {
        try Data("[package]\nname = \"unsigned\"\n".utf8)
            .write(to: root.appendingPathComponent("manifest.toml"))
        XCTAssertThrowsError(
            try ActrPackageManifestReader.read(fromRoot: root, requireSignature: true, additionalTrustedKeys: [])
        )
    }

    func testSignatureCheckRunsBeforeTheManifestIsParsed() throws {
        // Not even valid TOML: the missing signature must throw first.
        try Data("not toml at all".utf8)
            .write(to: root.appendingPathComponent("manifest.toml"))
        XCTAssertThrowsError(
            try ActrPackageManifestReader.read(fromRoot: root, requireSignature: true, additionalTrustedKeys: [])
        )
    }
}
