import ActrBindings
import ActriumCore
import ActriumIPC
import Foundation
import os
import Testing
@testable import Actrium

struct RealmDiscoveryTests {
    @MainActor
    @Test func listsRealmTabsAcrossWindowsAndRejectsClosedSources() async throws {
        let firstWindow = BrowserViewModel()
        let secondWindow = BrowserViewModel()
        let discovery = Tab(title: "ACTR Discovery", systemTabType: .actrDiscovery)
        let firstSource = Tab(title: "First Front")
        let secondSource = Tab(title: "Second Front")
        let closedSource = Tab(title: "Closed Front")
        firstWindow.tabs = [discovery, firstSource, Tab(title: "Unbound")]
        secondWindow.tabs = [secondSource]

        let bindings = RealmServiceBindings()
        bindings.openTabs = { firstWindow.tabs + secondWindow.tabs }
        for tab in [firstSource, secondSource, closedSource] {
            bindings.attach(try makeBinding(), to: tab.id)
        }

        let list = try await send(.listTabs, from: discovery.id, to: bindings)
        guard case .tabs(let sources) = list else { Issue.record("Expected source tabs"); return }
        #expect(sources.map(\.tabId) == [firstSource.id, secondSource.id])
        #expect(sources.map(\.title) == ["First Front", "Second Front"])
        #expect(sources.map(\.realm) == ["demo@example.test", "demo@example.test"])

        secondWindow.tabs = []
        let second = try #require(sources.first(where: { $0.tabId == secondSource.id }))
        let selection = try await send(
            .discover(sourceTabId: second.tabId, sourceBindingId: second.bindingId), from: discovery.id, to: bindings
        )
        guard case .failure(let failure) = selection else { Issue.record("Expected a closed source failure"); return }
        #expect(failure.message == "The source Realm tab is no longer available.")

        let unauthorized = try await send(.listTabs, from: firstSource.id, to: bindings)
        guard case .failure = unauthorized else { Issue.record("Expected a non-Discovery tab to be rejected"); return }
    }

    @MainActor
    @Test func rejectsSelectionWhenTheTabSwitchesRealmsBeforeDiscovery() async throws {
        let window = BrowserViewModel()
        let discovery = Tab(title: "ACTR Discovery", systemTabType: .actrDiscovery)
        let tab = Tab(title: "First Front")
        window.tabs = [discovery, tab]
        let bindings = RealmServiceBindings()
        bindings.openTabs = { window.tabs }
        let original = try makeBinding()
        bindings.attach(original, to: tab.id)

        let list = try await send(.listTabs, from: discovery.id, to: bindings)
        guard case .tabs(let sources) = list else {
            Issue.record("Expected source tabs")
            return
        }
        let selection = try #require(sources.first)
        let originalId = await original.id
        #expect(selection.bindingId == originalId)
        #expect(selection.realm == "demo@example.test")

        let replacement = try makeBinding(realm: "other@example.test")
        // Keep a stale request from opening a network connection if it reaches the replacement.
        await replacement.stop()
        window.tabs[1].title = "Second Front"
        bindings.attach(replacement, to: tab.id)
        let response = try await send(
            .discover(sourceTabId: selection.tabId, sourceBindingId: selection.bindingId),
            from: discovery.id, to: bindings
        ) { _ in
            Issue.record("A stale selection must not publish another Realm's graph")
        }
        guard case .failure(let failure) = response else {
            Issue.record("Expected a stale selection failure")
            return
        }
        #expect(failure.message == "The selected Realm Front changed. Return to Realm Tabs and select it again.")

        let refreshed = try await send(.listTabs, from: discovery.id, to: bindings)
        guard case .tabs(let currentSources) = refreshed else {
            Issue.record("Expected refreshed source tabs")
            return
        }
        let current = try #require(currentSources.first)
        #expect(current.tabId == selection.tabId)
        #expect(current.bindingId != selection.bindingId)
        #expect(current.realm == "other@example.test")
    }

    @MainActor
    @Test func publishesTheProfileInTheDiscoveryReplyStream() async throws {
        let discovery = Tab(title: "ACTR Discovery", systemTabType: .actrDiscovery)
        let tab = Tab(title: "Front")
        let binding = try makeBinding()
        let bindings = RealmServiceBindings()
        bindings.openTabs = { [discovery, tab] }
        bindings.attach(binding, to: tab.id)

        var receivedProfile = false
        let response = try await send(
            .discover(sourceTabId: tab.id, sourceBindingId: await binding.id), from: discovery.id, to: bindings
        ) { payload in
            if case .progress(.profile(let graph)) = payload {
                receivedProfile = true
                #expect(graph.realm == "demo@example.test")
                #expect(graph.frontId == nil)
            }
            // Stop before the request would start a real Realm connection.
            throw RealmServiceError(message: "Stopped after profile")
        }
        #expect(receivedProfile)
        guard case .failure(let failure) = response else {
            Issue.record("Expected a terminal failure reply")
            return
        }
        #expect(failure.message == "Stopped after profile")
    }

    @MainActor
    private func send(
        _ operation: RealmDiscoveryRequest.Operation, from tabId: UUID, to bindings: RealmServiceBindings,
        publish: @escaping @MainActor (RealmDiscoveryReply.Payload) throws -> Void = { _ in }
    ) async throws -> RealmDiscoveryReply.Payload {
        let request = RealmDiscoveryRequest(id: UUID(), operation: operation)
        let data = try JSONEncoder().encode(request)
        let response = try await bindings.discoveryReply(
            to: String(decoding: data, as: UTF8.self), from: tabId
        ) { json, terminal, validate in
            try validate()
            let update = try JSONDecoder().decode(RealmDiscoveryReply.self, from: Data(json.utf8))
            #expect(update.id == request.id)
            if case .progress = update.payload {
                #expect(!terminal)
                try publish(update.payload)
            } else if case .failure = update.payload {
                #expect(terminal)
            }
        }
        let reply = try JSONDecoder().decode(RealmDiscoveryReply.self, from: Data(response.utf8))
        #expect(reply.id == request.id)
        return reply.payload
    }

    private func makeBinding(realm: String = "demo@example.test") throws -> RealmServiceBinding {
        let profile = profile(dependencies: [], realm: realm)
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

    @Test func resolvesOnlyThePrimaryServiceDependenciesUsingTheFrontLookup() async throws {
        let realm = "demo@example.test"
        let lookup = FrontLookup(realm: realm)
        let updates = DiscoveryUpdates()
        let profile = profile(dependencies: [
            .init(alias: "worker", targetPackage: "worker"),
            .init(alias: "cache", targetPackage: "cache"),
            .init(alias: "blocked", targetPackage: "blocked"),
            .init(alias: "warm-worker", targetPackage: "worker"),
        ])

        let results = try await RealmServiceBinding.discoverDependencies(in: profile, publish: { update, _ in
            await updates.record(update)
        }) { type in
            try await lookup.discover(type)
        }

        #expect(results.map(\.alias) == ["blocked", "cache", "warm-worker", "worker"])
        #expect(results.map(\.actrType) == [
            "example.test/blocked@1.0.0", "example.test/cache@1.0.0",
            "example.test/worker@1.0.0", "example.test/worker@1.0.0",
        ])
        #expect(results.map(\.actrId) == [nil, nil, "2a.\(realm)", "2a.\(realm)"])
        #expect(results[0].errorMessage != nil)
        #expect(results[1...].allSatisfy { $0.errorMessage == nil })
        let requests = await lookup.requests
        #expect(requests.sorted() == ["blocked", "cache", "worker"])
        let batches = await updates.values.compactMap { update -> [RealmDiscoveryDependency]? in
            guard case .dependencies(let dependencies) = update else { return nil }
            return dependencies
        }
        #expect(batches.count == 3)
        #expect(batches.flatMap { $0 }.sorted { $0.alias < $1.alias } == results)

        let snapshot = RealmDiscoverySnapshot(
            realm: realm, frontType: profile.packageType, frontId: "1.\(realm)",
            serviceType: profile.serviceType, serviceId: "2.\(realm)", dependencies: results
        )
        let encoded = try JSONEncoder().encode(snapshot)
        #expect(try JSONDecoder().decode(RealmDiscoverySnapshot.self, from: encoded) == snapshot)
    }

    @Test func displaysTheConnectedServiceWhenDiscoveryWouldReturnADifferentService() async throws {
        let realm = "demo@example.test"
        let lookup = FrontLookup(realm: realm)
        let updates = DiscoveryUpdates()
        let profile = profile(dependencies: [.init(alias: "worker", targetPackage: "worker")])
        let result = try await RealmServiceBinding.discoverySnapshot(
            in: profile, publish: { update, _ in await updates.record(update) }
        ) {
            RealmServiceBinding.DiscoveryConnection(
                front: ActrId(realm: realm, serialNumber: 1),
                service: ActrId(realm: realm, serialNumber: 2),
                prepareService: { target in #expect(target == ActrId(realm: realm, serialNumber: 2)) },
                lookup: { try await lookup.discover($0) },
                validate: {}
            )
        }

        #expect(result.snapshot.serviceId == "2.\(realm)")
        #expect(result.snapshot.dependencies.map(\.actrId) == ["2a.\(realm)"])
        let requests = await lookup.requests
        #expect(requests == ["worker"])
        let progress = await updates.values
        #expect(progress.count == 3)
        #expect(progress.dropFirst().first == .connected(frontId: "1.\(realm)", serviceId: "2.\(realm)"))
    }

    @Test func keepsTheProfileWithoutReportingADisconnectedCachedService() async throws {
        let realm = "demo@example.test"
        let service = ActrId(realm: realm, serialNumber: 2)
        let peer = DiscoveryPeer()
        let connection = RealmServiceBinding.DiscoveryConnection(
            front: ActrId(realm: realm, serialNumber: 1), service: service,
            prepareService: { try await peer.prepare($0) },
            lookup: { _ in
                Issue.record("This Profile has no dependency lookups")
                return nil
            },
            validate: {}
        )
        let profile = profile(dependencies: [])
        let first = try await RealmServiceBinding.discoverySnapshot(in: profile, publish: { _, _ in }) { connection }
        #expect(first.snapshot.serviceId == "2.\(realm)")

        await peer.disconnect()
        let updates = DiscoveryUpdates()
        do {
            _ = try await RealmServiceBinding.discoverySnapshot(in: profile, publish: { update, _ in
                await updates.record(update)
            }) {
                connection
            }
            Issue.record("Expected the cached Service check to fail")
        } catch let error as RealmServiceError {
            #expect(error.message == "Service disconnected")
        }
        let preparedTargets = await peer.preparedTargets
        #expect(preparedTargets == [service, service])
        let progress = await updates.values
        #expect(progress.count == 1)
        guard case .profile(let graph) = progress.first else {
            Issue.record("Expected to keep the declared Profile graph")
            return
        }
        #expect(graph.serviceType == profile.serviceType)
        #expect(graph.serviceId == nil)
    }

    @Test func invalidatesTheGraphWhenServiceChangesDuringDependencyLookup() async throws {
        let realm = "demo@example.test"
        let serviceA = ActrId(realm: realm, serialNumber: 2)
        let serviceB = ActrId(realm: realm, serialNumber: 3)
        let currentService = OSAllocatedUnfairLock(initialState: serviceA)
        let updates = DiscoveryUpdates()
        let profile = profile(dependencies: [.init(alias: "worker", targetPackage: "worker")])

        do {
            _ = try await RealmServiceBinding.discoverySnapshot(in: profile, publish: { update, _ in
                await updates.record(update)
            }) {
                RealmServiceBinding.DiscoveryConnection(
                    front: ActrId(realm: realm, serialNumber: 1), service: serviceA,
                    prepareService: { _ in },
                    lookup: { _ in
                        currentService.withLock { $0 = serviceB }
                        return ActrId(realm: realm, serialNumber: 42)
                    },
                    validate: {
                        guard currentService.withLock({ $0 }) == serviceA else {
                            throw RealmDiscoveryConnectionChanged()
                        }
                    }
                )
            }
            Issue.record("Expected the stale graph to fail")
        } catch is RealmDiscoveryConnectionChanged {
            let progress = await updates.values
            #expect(progress.count == 2)
            #expect(progress.last == .connected(frontId: "1.\(realm)", serviceId: "2.\(realm)"))
        }
    }

    @Test func publishesTheDeclaredGraphBeforeAttemptingAnOfflineConnection() async throws {
        let updates = DiscoveryUpdates()
        let profile = profile(dependencies: [.init(alias: "worker", targetPackage: "worker")])

        do {
            _ = try await RealmServiceBinding.discoverySnapshot(in: profile, publish: { update, _ in
                await updates.record(update)
            }) {
                let published = await updates.values
                #expect(published.count == 1)
                throw RealmServiceError(message: "Primary Service offline")
            }
            Issue.record("Expected the offline connection to fail")
        } catch let error as RealmServiceError {
            #expect(error.message == "Primary Service offline")
        }

        let published = await updates.values
        guard case .profile(let graph) = published.first else {
            Issue.record("Expected a declared graph even though the primary Service is offline")
            return
        }
        #expect(graph.frontType == profile.packageType)
        #expect(graph.serviceType == profile.serviceType)
        #expect(graph.frontId == nil)
        #expect(graph.serviceId == nil)
        #expect(graph.dependencies.map(\.alias) == ["worker"])
        #expect(graph.dependencies.map(\.actrType) == ["example.test/worker@1.0.0"])
    }

    @Test func doesNotQueryWhenThePrimaryServiceHasNoMappings() async throws {
        let lookup = FrontLookup(realm: "demo@example.test")
        let results = try await RealmServiceBinding.discoverDependencies(in: profile(dependencies: [])) { type in
            try await lookup.discover(type)
        }

        #expect(results.isEmpty)
        let requests = await lookup.requests
        #expect(requests.isEmpty)
    }

    private func profile(dependencies: [RealmDependencyInfo], realm: String = "demo@example.test") -> AppProfileInfo {
        let packages = [
            package("front", dependencies: [.init(alias: "service", targetPackage: "service")]),
            package("service", dependencies: dependencies),
            package("worker", dependencies: [.init(alias: "nested", targetPackage: "nested")]),
            package("cache"),
            package("blocked"),
            package("nested"),
        ]
        return AppProfileInfo(
            realmName: realm, applicationTemplateId: "demo", displayName: "Demo", status: "active", sequence: 1,
            primaryPackage: "service", frontPackage: "front", packages: packages,
            packageHref: packages[0].href, packageSha256: "", packageType: packages[0].actrType,
            serviceHref: packages[1].href, serviceSha256: "", serviceType: packages[1].actrType,
            issuerUrl: "https://example.test/issuer", providerId: "example.test"
        )
    }

    private func package(_ reference: String, dependencies: [RealmDependencyInfo] = []) -> RealmPackageInfo {
        RealmPackageInfo(
            reference: reference, href: "https://example.test/\(reference).actr",
            sha256: "", actrType: "example.test/\(reference)@1.0.0", dependencies: dependencies, localPath: nil
        )
    }
}

private actor DiscoveryPeer {
    private var connected = true
    private(set) var preparedTargets: [ActrId] = []

    func disconnect() {
        connected = false
    }

    func prepare(_ target: ActrId) throws {
        preparedTargets.append(target)
        guard connected else { throw RealmServiceError(message: "Service disconnected") }
    }
}

private actor DiscoveryUpdates {
    private(set) var values: [RealmDiscoveryProgress] = []

    func record(_ update: RealmDiscoveryProgress) {
        values.append(update)
    }
}

private actor FrontLookup {
    let realm: String
    private(set) var requests: [String] = []

    init(realm: String) {
        self.realm = realm
    }

    func discover(_ type: ActrType) throws -> ActrId? {
        requests.append(type.name)
        switch type.name {
        case "service":
            return ActrId(realm: realm, serialNumber: 3)
        case "worker":
            return ActrId(realm: realm, serialNumber: 42)
        case "cache":
            throw ActrError.NotFound(msg: "No route candidates")
        default:
            throw ActrError.DependencyNotFound(serviceName: type.name, detail: "Not in the Front lock")
        }
    }
}
