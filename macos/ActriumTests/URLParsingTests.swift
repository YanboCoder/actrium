import ActrBindings
import ActriumCore
import Foundation
import Testing
@testable import Actrium

@MainActor
struct URLParsingTests {
    private let vm = BrowserViewModel()

    @Test func libraryLinksLoadInNewTabsAndKeepTheSourcePage() throws {
        let viewModel = BrowserViewModel(saveBrowserSession: { _, _ in })
        let address = try #require(URL(string: "https://example.com/docs/start?tab=one"))
        for page: SystemTabType in [.history, .bookmarks] {
            let source = viewModel.openSystemTab(page)
            let count = viewModel.tabs.count
            viewModel.openURLInNewTab(address)

            #expect(viewModel.tabs.count == count + 1)
            #expect(viewModel.currentTabId != source.id)
            #expect(viewModel.currentTab?.url == address)
            #expect(viewModel.tabs.first { $0.id == source.id }?.url == page.aboutURL)
        }
    }

    @Test func packageLinksKeepTheirExistingConfirmationFlow() throws {
        let viewModel = BrowserViewModel(saveBrowserSession: { _, _ in })
        let source = viewModel.openSystemTab(.history)
        let address = try #require(URL(string: "https://example.com/\(UUID())/front.actr"))
        let tabIDs = viewModel.tabs.map(\.id)

        viewModel.openURLInNewTab(address)

        #expect(viewModel.pendingPackageDownload?.url == address)
        #expect(viewModel.tabs.map(\.id) == tabIDs)
        #expect(viewModel.currentTabId == source.id)
    }

    // MARK: - Full URL Pass-through

    @Test func parseURL_httpURL_passesThrough() {
        let url = vm.parseURL("http://example.com")
        #expect(url?.absoluteString == "http://example.com")
    }

    @Test func parseURL_httpsURL_passesThrough() {
        let url = vm.parseURL("https://www.google.com/search?q=test")
        #expect(url?.absoluteString == "https://www.google.com/search?q=test")
    }

    @Test func parseURL_aboutURL_passesThrough() {
        let url = vm.parseURL("about:blank")
        #expect(url?.absoluteString == "about:blank")
    }

    @Test func actrDiscoveryNavigatesInTheCurrentTab() throws {
        let sourceId = try #require(vm.currentTabId)
        let bindings = RealmServiceBindings.shared
        bindings.attach(try makeRealmBinding(), to: sourceId)
        defer { bindings.remove(sourceId) }
        let other = vm.addNewTab(focusAddressBar: false)
        vm.switchToTab(id: sourceId)

        vm.navigateCurrentTab(to: "about:actr-discovery")

        #expect(vm.currentTab?.systemTabType?.rawValue == "actrDiscovery")
        #expect(vm.currentTab?.url?.absoluteString == "about:actr-discovery")
        #expect(vm.currentTab?.contentType == .reactNative(bundleFingerprint: "system.actrDiscovery"))
        #expect(vm.currentTabId == sourceId)
        #expect(vm.tabs.map(\.id) == [sourceId, other.id])
        #expect(bindings.binding(for: sourceId) == nil)
    }

    @Test func parseURL_actriumScheme_passesThrough() {
        let url = vm.parseURL("actro://settings")
        #expect(url?.absoluteString == "actro://settings")
    }

    @Test func actriumArchiveURL_isNotMisclassifiedAsLocalPath() {
        #expect(vm.isLocalFilePath("actro:///tmp/example.actr") == false)
        #expect(vm.parseURL("actro:///tmp/example.actr")?.path == "/tmp/example.actr")
    }

    @Test func actriumPackageURLsResolveTheCompleteBundleID() throws {
        let appID = "publisher.develenv.com/counterapp@0.1.0"
        let localURL = try #require(ActriumAppURLScheme.appURL(filePath: "/tmp/front.actr"))
        let legacyURL = ActriumAppURLScheme.appURL(bundleId: "com.example.app/")

        #expect(ActriumAppURLScheme.bundleId(from: ActriumAppURLScheme.appURL(bundleId: appID)) == appID)
        #expect(ActriumAppURLScheme.bundleId(from: legacyURL) == "com.example.app")
        #expect(ActriumAppURLScheme.bundleId(from: localURL) == nil)
    }

    @Test func plainArchivePath_isStillRecognizedAsLocalPath() {
        #expect(vm.isLocalFilePath("/tmp/example.actr"))
        #expect(vm.isLocalFilePath("example.actr"))
    }

    // MARK: - Domain-like Input (auto-prefix https)

    @Test func parseURL_domainWithDot_addsHttps() {
        let url = vm.parseURL("example.com")
        #expect(url?.absoluteString == "https://example.com")
    }

    @Test func parseURL_domainWithSubdomain_addsHttps() {
        let url = vm.parseURL("www.google.com")
        #expect(url?.absoluteString == "https://www.google.com")
    }

    @Test func parseURL_domainWithPath_addsHttps() {
        let url = vm.parseURL("github.com/user/repo")
        #expect(url?.absoluteString == "https://github.com/user/repo")
    }

    @Test func parseURL_ipAddress_addsHttps() {
        let url = vm.parseURL("192.168.1.1")
        #expect(url?.absoluteString == "https://192.168.1.1")
    }

    // MARK: - Search Query Fallback

    @Test func parseURL_plainText_fallsToSearch() {
        let url = vm.parseURL("hello world")
        #expect(url != nil)
        let str = url!.absoluteString
        #expect(str.contains("google.com") || str.contains("bing.com") || str.contains("duckduckgo.com"))
    }

    @Test func parseURL_singleWord_fallsToSearch() {
        let url = vm.parseURL("weather")
        #expect(url != nil)
        let str = url!.absoluteString
        #expect(str.contains("google.com") || str.contains("bing.com") || str.contains("duckduckgo.com"))
    }

    @Test func parseURL_textWithSpaceAndDot_fallsToSearch() {
        // Contains both space and dot — should be treated as search
        let url = vm.parseURL("hello world. how are you")
        #expect(url != nil)
        let str = url!.absoluteString
        #expect(str.contains("google.com") || str.contains("bing.com") || str.contains("duckduckgo.com"))
    }

    private func makeRealmBinding() throws -> RealmServiceBinding {
        let profile = AppProfileInfo(
            realmName: "demo@example.test", applicationTemplateId: "demo",
            displayName: "Demo", status: "active", sequence: 1,
            primaryPackage: "service", frontPackage: "front", packages: [],
            packageHref: "https://example.test/front.actr", packageSha256: "",
            packageType: "example.test/front@1.0.0", serviceHref: "https://example.test/service.actr",
            serviceSha256: "", serviceType: "example.test/service@1.0.0",
            issuerUrl: "https://example.test/issuer", providerId: "example.test"
        )
        let body = Data(#"{"provider":{"signaling":[{"url":"wss://example.test","priority":0}],"ice":[]}}"#.utf8)
        return try RealmServiceBinding(
            profile: profile, verifiedProfileBody: body, front: Data(),
            metadata: ActriumSessionMetadata(
                program: ProgramRelease(publisher: "example.test", name: "service", version: "1.0.0"),
                packageDigest: Data(), guestDigest: Data(), protocolFingerprint: Data(),
                runtime: ActriumRuntime(actriumVersion: "1.0.0", frontHostApi: "1.0", keelApi: "1.0"),
                programCapabilities: [], routes: []
            ),
            trustedFrontKey: Data(), capabilitiesJSON: #"{"hostModules":{}}"#, permissions: []
        )
    }
}
