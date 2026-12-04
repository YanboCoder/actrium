import Foundation
import CryptoKit
import Testing
@testable import Actrium

/// Covers the shell-side package pipeline and instance-store contracts added
/// for the 15-B prototype: link policy, key id, instance addresses,
/// create/recover semantics, and the 05 §15 cache validation ordering.
@MainActor
struct ActrPackagePipelineTests {

    // MARK: - Direct-link policy

    @Test func packageLinkPolicy_acceptsHTTPSActrArchive() {
        #expect(ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "https://cdn.example.com/app.actr")!
        ))
        #expect(ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "https://cdn.example.com/app.ACTR")!
        ))
    }

    @Test func packageLinkPolicy_rejectsNonActrPath() {
        #expect(!ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "https://cdn.example.com/app.zip")!
        ))
        #expect(!ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "https://cdn.example.com/app.actr.zip")!
        ))
    }

    @Test func packageLinkPolicy_allowsLoopbackHTTPOnly() {
        #expect(ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "http://localhost:8080/app.actr")!
        ))
        #expect(ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "http://127.0.0.1/app.actr")!
        ))
        #expect(!ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "http://cdn.example.com/app.actr")!
        ))
    }

    @Test func packageLinkPolicy_rejectsUnsupportedSchemes() {
        #expect(!ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "ftp://cdn.example.com/app.actr")!
        ))
        #expect(!ActrPackageLinkPolicy.isPackageDownloadURL(
            URL(string: "file:///tmp/app.actr")!
        ))
    }

    // MARK: - Trust store key id

    @Test func keyId_matchesActrPackPrefix() {
        let key = Data((0..<32).map { UInt8($0) })
        let hex = SHA256.hash(data: key).map { String(format: "%02x", $0) }.joined()
        let expected = "actr-pub-" + String(hex.prefix(16))

        let keyId = ActrPackageTrustStore.keyId(for: key)
        #expect(keyId == expected)
        // "actr-pub-" (9) + 16 hex characters — not 32.
        #expect(keyId.count == 25)
    }

    // MARK: - Instance address

    @Test func localInstanceAddress_usesLastPathComponentAsLabel() throws {
        let address = try #require(URL(string: "actr://abc.actr.alt/1234567890ab"))
        #expect(ActrInstanceAddress.isLocalInstanceURL(address))
        #expect(address.lastPathComponent == "1234567890ab")
        // Regression guard: pathComponents.first is "/" for hierarchical URLs.
        #expect(address.pathComponents.first == "/")
    }

    @Test func formalRealmAndHTTPSAddressesAreNotLocalInstances() {
        #expect(!ActrInstanceAddress.isLocalInstanceURL(
            URL(string: "actr://acme.com/k7m2q9xh")!
        ))
        #expect(!ActrInstanceAddress.isLocalInstanceURL(
            URL(string: "https://abc.actr.alt/1234567890ab")!
        ))
    }

    // MARK: - Instance store (mock skeleton, 15-B B6/B7)

    @Test func serviceCreate_isIdempotentPerKey() async throws {
        let (store, storeURL) = makeStore()
        defer { try? FileManager.default.removeItem(at: storeURL) }

        let first = try await store.serviceCreate(
            packagePath: "/tmp/a.actr",
            packageDigest: "sha256-a",
            displayName: "A",
            idempotencyKey: "create-1"
        )
        let retried = try await store.serviceCreate(
            packagePath: "/tmp/b.actr",
            packageDigest: "sha256-b",
            displayName: "B",
            idempotencyKey: "create-1"
        )

        #expect(first.actrId == retried.actrId)
        #expect(retried.packageDigest == "sha256-a")
        #expect(store.knownDigest(actrId: first.actrId) == "sha256-a")
    }

    @Test func serviceCreate_newKeyCreatesDistinctInstance() async throws {
        let (store, storeURL) = makeStore()
        defer { try? FileManager.default.removeItem(at: storeURL) }

        let first = try await store.serviceCreate(
            packagePath: "/tmp/a.actr",
            packageDigest: "sha256-a",
            displayName: nil,
            idempotencyKey: "create-1"
        )
        let second = try await store.serviceCreate(
            packagePath: "/tmp/a.actr",
            packageDigest: "sha256-a",
            displayName: nil,
            idempotencyKey: "create-2"
        )

        #expect(first.actrId != second.actrId)
        #expect(first.actrId.hasPrefix("actr-local-"))
    }

    @Test func serviceRecover_matchesPersistedActrAndDigest() async throws {
        let (store, storeURL) = makeStore()
        defer { try? FileManager.default.removeItem(at: storeURL) }

        let created = try await store.serviceCreate(
            packagePath: "/tmp/a.actr",
            packageDigest: "sha256-a",
            displayName: "A",
            idempotencyKey: "create-1"
        )
        let recovered = try await store.serviceRecover(
            actrId: created.actrId,
            expectedPackageDigest: "sha256-a"
        )

        #expect(recovered.actrId == created.actrId)
        #expect(recovered.packageDigest == "sha256-a")
    }

    @Test func serviceRecover_rejectsDigestMismatch() async throws {
        let (store, storeURL) = makeStore()
        defer { try? FileManager.default.removeItem(at: storeURL) }

        let created = try await store.serviceCreate(
            packagePath: "/tmp/a.actr",
            packageDigest: "sha256-a",
            displayName: nil,
            idempotencyKey: "create-1"
        )

        await #expect(throws: ActrServiceInstanceError.self) {
            try await store.serviceRecover(
                actrId: created.actrId,
                expectedPackageDigest: "sha256-other"
            )
        }
    }

    @Test func serviceRecover_unknownActrThrowsServiceNotFound() async {
        let (store, storeURL) = makeStore()
        defer { try? FileManager.default.removeItem(at: storeURL) }

        await #expect(throws: ActrServiceInstanceError.self) {
            try await store.serviceRecover(
                actrId: "actr-local-missing",
                expectedPackageDigest: "sha256-a"
            )
        }
    }

    @Test func resolveActrId_usesAddressLabelTail() async throws {
        let (store, storeURL) = makeStore()
        defer { try? FileManager.default.removeItem(at: storeURL) }

        let created = try await store.serviceCreate(
            packagePath: "/tmp/a.actr",
            packageDigest: "sha256-a",
            displayName: nil,
            idempotencyKey: "create-1"
        )
        let address = try #require(URL(string:
            "actr://test.actr.alt/\(created.actrId.suffix(12))"
        ))

        #expect(store.resolveActrId(byAddressLabel: address.lastPathComponent) == created.actrId)
        // The old `pathComponents.first` bug must not resolve anything.
        #expect(store.resolveActrId(byAddressLabel: address.pathComponents.first ?? "") == nil)
    }

    @Test func instanceStore_persistsAcrossReopen() async throws {
        let (store, storeURL) = makeStore()
        defer { try? FileManager.default.removeItem(at: storeURL) }

        let created = try await store.serviceCreate(
            packagePath: "/tmp/a.actr",
            packageDigest: "sha256-a",
            displayName: nil,
            idempotencyKey: "create-1"
        )

        let reopened = MockActrServiceInstanceStore(storeURL: storeURL)
        #expect(reopened.knownDigest(actrId: created.actrId) == "sha256-a")
        #expect(reopened.resolveActrId(byAddressLabel: String(created.actrId.suffix(12))) == created.actrId)
    }

    @Test func errorDescriptions_useStableCodes() {
        #expect(ActrServiceInstanceError.instanceNotFound(actrId: "a")
            .localizedDescription.contains("SERVICE_NOT_FOUND"))
        #expect(ActrServiceInstanceError.digestMismatch(expected: "a", actual: "b")
            .localizedDescription.contains("PACKAGE_DIGEST_MISMATCH"))
    }

    // MARK: - Cache extraction validation (05 §15)

    @Test func extractValidation_commitsOnlyAfterPassing() throws {
        let digest = uniqueDigest()
        let archive = try makeArchive()
        defer { cleanupCache(digest); try? FileManager.default.removeItem(at: archive) }

        var destinationExistedDuringValidation = true
        var stagingExisted = false
        let root = try ActrPackageCache.extractArchiveIfNeeded(archive, digest: digest) { staging in
            stagingExisted = FileManager.default.fileExists(atPath: staging.appendingPathComponent("manifest.toml").path)
            destinationExistedDuringValidation = FileManager.default.fileExists(
                atPath: ActrPackageCache.extractedURL(forDigest: digest).path
            )
        }

        #expect(stagingExisted)
        #expect(!destinationExistedDuringValidation)
        #expect(FileManager.default.fileExists(atPath: root.appendingPathComponent("manifest.toml").path))
    }

    @Test func extractValidation_failureLeavesNoCachedExtraction() throws {
        let digest = uniqueDigest()
        let archive = try makeArchive()
        defer { cleanupCache(digest); try? FileManager.default.removeItem(at: archive) }

        #expect(throws: ValidationFailure.self) {
            _ = try ActrPackageCache.extractArchiveIfNeeded(archive, digest: digest) { _ in
                throw ValidationFailure()
            }
        }

        #expect(!FileManager.default.fileExists(
            atPath: ActrPackageCache.extractedURL(forDigest: digest).path
        ))
    }

    @Test func extractValidation_runsAgainOnCacheHit() throws {
        let digest = uniqueDigest()
        let archive = try makeArchive()
        defer { cleanupCache(digest); try? FileManager.default.removeItem(at: archive) }

        let first = try ActrPackageCache.extractArchiveIfNeeded(archive, digest: digest)
        var validatedRoots: [URL] = []
        let second = try ActrPackageCache.extractArchiveIfNeeded(archive, digest: digest) { root in
            validatedRoots.append(root)
        }

        #expect(first == second)
        #expect(validatedRoots.count == 1)
        #expect(validatedRoots.first?.standardizedFileURL == first.standardizedFileURL)
    }

    @Test func installArchive_isContentAddressedAndDeduplicated() throws {
        let digest = uniqueDigest()
        let archive = try makeArchive()
        defer { cleanupCache(digest); try? FileManager.default.removeItem(at: archive) }

        let first = try ActrPackageCache.installArchive(at: archive, digest: digest)
        let second = try ActrPackageCache.installArchive(at: archive, digest: digest)

        #expect(first == second)
        #expect(first.lastPathComponent == "package.actr")
    }

    // MARK: - Helpers

    @Test func restoredPackageTabKeepsPersistedSessionTitle() throws {
        let packageDir = try makeDevelopmentPackage()
        defer { try? FileManager.default.removeItem(at: packageDir) }
        let packageAddress = try #require(
            ActriumAppURLScheme.appURL(filePath: packageDir.path)
        ).absoluteString
        let viewModel = BrowserViewModel(saveBrowserSession: { _, _ in })
        // A guest-set dynamic title must survive a restart restore even
        // though importACTRPackage titles the tab with the manifest name.
        let savedTitle = "Demo (3 unread)"
        viewModel.restoreSessionIfNeeded {
            BrowserDataRepository.RestoredSession(tabs: [
                .init(id: UUID(), title: savedTitle, address: packageAddress)
            ], activeTabIndex: 0)
        }

        let restored = try #require(viewModel.tabs.first { $0.title == savedTitle })
        #expect(restored.verifiedAppName == "Demo Package")
        #expect(viewModel.tabs.contains { $0.title == "Demo Package" && $0.id != restored.id } == false)
    }

    @Test func inPlacePackageNavigationRejectsPreviousContentTitle() throws {
        let packageDir = try makeDevelopmentPackage()
        defer { try? FileManager.default.removeItem(at: packageDir) }
        let packageAddress = try #require(
            ActriumAppURLScheme.appURL(filePath: packageDir.path)
        ).absoluteString
        let viewModel = BrowserViewModel(saveBrowserSession: { _, _ in })
        let tabId = try #require(viewModel.currentTabId)

        viewModel.navigateCurrentTab(to: packageAddress)
        let tab = try #require(viewModel.tabs.first { $0.id == tabId })
        #expect(tab.title == "Demo Package")
        #expect(tab.reloadNonce == 1)

        NotificationCenter.default.post(
            name: .tabTitleChanged,
            object: nil,
            userInfo: ["tabId": tabId, "title": "Stale", "reloadKey": 0]
        )
        #expect(viewModel.tabs[0].title == "Demo Package")
    }

    @Test func packageReloadRefreshesVerifiedIdentityFromChangedManifest() throws {
        let packageDir = try makeDevelopmentPackage()
        defer { try? FileManager.default.removeItem(at: packageDir) }
        let tabId = UUID()
        var tab = Tab(title: "Demo Package", id: tabId)
        tab.url = URL(fileURLWithPath: packageDir.path, isDirectory: true)
        tab.appId = "publisher.example/demo@0.0.1"
        tab.verifiedAppName = "Demo Package"
        let viewModel = BrowserViewModel(saveBrowserSession: { _, _ in })
        viewModel.tabs = [tab]
        viewModel.currentTabId = tabId

        let manifestURL = packageDir.appendingPathComponent("manifest.toml")
        let original = try String(contentsOf: manifestURL, encoding: .utf8)
        let updated = original
            .replacingOccurrences(of: "name = \"demo\"", with: "name = \"updated\"")
            .replacingOccurrences(of: "title = \"Demo Package\"", with: "title = \"Updated Package\"")
        #expect(updated != original)
        try updated.write(to: manifestURL, atomically: true, encoding: .utf8)

        viewModel.reloadCurrentTab()
        let reloaded = try #require(viewModel.tabs.first { $0.id == tabId })
        #expect(reloaded.reloadNonce == 1)
        #expect(reloaded.appId == "publisher.example/updated@0.0.1")
        #expect(reloaded.verifiedAppName == "Updated Package")
        #expect(reloaded.title == "Updated Package")
    }

    private func makeDevelopmentPackage() throws -> URL {
        let fm = FileManager.default
        let packageDir = fm.temporaryDirectory
            .appendingPathComponent("actr-test-package-\(UUID().uuidString)", isDirectory: true)
        try fm.createDirectory(at: packageDir, withIntermediateDirectories: true)
        let workloadDir = packageDir.appendingPathComponent("workload", isDirectory: true)
        try fm.createDirectory(at: workloadDir, withIntermediateDirectories: true)
        let guestJS = "console.log('demo')\n"
        try guestJS.write(
            to: workloadDir.appendingPathComponent("guest.js"),
            atomically: true,
            encoding: .utf8
        )
        let guestData = Data(guestJS.utf8)
        let guestDigest = SHA256.hash(data: guestData)
            .map { String(format: "%02x", $0) }
            .joined()
        try """
        format = "actr-package/2"

        [actr]
        publisher = "publisher.example"
        name = "demo"
        version = "0.0.1"

        [workload]
        profile = "keel.guest/1"
        entry = "workload/guest.js"

        [workload.keel]
        runtime = "js"
        guest-api = "keel.guest/1"

        [host]
        profile = "actr.host/1"
        api = "^1.0.0"
        required-capabilities = []

        [signature]
        algorithm = "ed25519"
        key-id = "actr-pub-0000000000000000"

        [extensions.actrium]
        title = "Demo Package"

        [[files]]
        path = "workload/guest.js"
        role = "workload"
        media-type = "text/javascript"
        size = \(guestData.count)
        sha256 = "\(guestDigest)"
        """.write(
            to: packageDir.appendingPathComponent("manifest.toml"),
            atomically: true,
            encoding: .utf8
        )
        return packageDir
    }

    private func makeStore() -> (MockActrServiceInstanceStore, URL) {
        let storeURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("actr-instances-\(UUID().uuidString).json")
        return (MockActrServiceInstanceStore(storeURL: storeURL), storeURL)
    }

    /// 64-char lowercase hex, the shape of a real sha256 digest (cache paths
    /// validate it).
    private func uniqueDigest() -> String {
        let hex: (UUID) -> String = { $0.uuidString.replacingOccurrences(of: "-", with: "").lowercased() }
        return hex(UUID()) + hex(UUID())
    }

    private func makeArchive() throws -> URL {
        let fm = FileManager.default
        let source = fm.temporaryDirectory
            .appendingPathComponent("actr-cache-src-\(UUID().uuidString)", isDirectory: true)
        try fm.createDirectory(at: source, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: source) }
        try "name = \"demo\"\n".write(
            to: source.appendingPathComponent("manifest.toml"),
            atomically: true,
            encoding: .utf8
        )
        try "console.log('demo')\n".write(
            to: source.appendingPathComponent("unified-app.js"),
            atomically: true,
            encoding: .utf8
        )

        let archive = fm.temporaryDirectory
            .appendingPathComponent("actr-cache-\(UUID().uuidString).actr")
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/ditto")
        // No --keepParent: the archive must expose manifest.toml at its root,
        // matching how `.actr` packages are laid out.
        process.arguments = ["-c", "-k", "--sequesterRsrc", source.path, archive.path]
        try process.run()
        process.waitUntilExit()
        #expect(process.terminationStatus == 0)
        return archive
    }

    private func cleanupCache(_ digest: String) {
        let fm = FileManager.default
        try? fm.removeItem(at: ActrPackageCache.extractedURL(forDigest: digest))
        try? fm.removeItem(at: ActrPackageCache.archiveURL(forDigest: digest).deletingLastPathComponent())
    }
}

private struct ValidationFailure: Error {}
