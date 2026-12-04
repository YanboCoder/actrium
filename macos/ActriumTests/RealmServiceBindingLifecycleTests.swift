import ActrBindings
import ActriumIPC
import Foundation
import Testing
@testable import Actrium

private actor ControlledRealmServiceBinding: RealmServiceReplyStreaming {
    let id = UUID()
    private var subscribeContinuation: CheckedContinuation<Void, Error>?
    private var subscribeGeneration: UInt64 = 0
    private var completesSubscribeImmediately = false
    private(set) var suspendCount = 0
    private var replyTeardown: CheckedContinuation<Void, Never>?
    private var pendingReplyRegistration: CheckedContinuation<Void, Never>?
    private var pausesNextReplyRegistration = false
    private(set) var replyRegistrationCount = 0

    func call(_ request: RealmServiceCall) async throws -> Data {
        Data()
    }

    func setCompletesSubscribeImmediately() {
        completesSubscribeImmediately = true
    }

    func subscribe(events: [String], generation: UInt64) async throws {
        subscribeGeneration = max(subscribeGeneration, generation)
        if completesSubscribeImmediately { return }
        try await withCheckedThrowingContinuation { continuation in
            subscribeContinuation = continuation
        }
    }

    func waitUntilSubscribeStarts() async {
        while subscribeContinuation == nil {
            await Task.yield()
        }
    }

    func completeSubscribe(with result: Result<Void, Error>) {
        let continuation = subscribeContinuation
        subscribeContinuation = nil
        continuation?.resume(with: result)
    }

    func suspendEvents(ifGeneration generation: UInt64) {
        guard generation >= subscribeGeneration else { return }
        suspendCount += 1
    }

    func stop() {}

    func registerReplyStream(
        _ streamId: String, subscriptionId: UUID,
        deliver: @escaping @Sendable (ActrBindings.DataChunk) async -> Void,
        fail: @escaping @Sendable (RealmServiceFailure) async -> Void
    ) async throws {
        replyRegistrationCount += 1
        if pausesNextReplyRegistration {
            pausesNextReplyRegistration = false
            await withCheckedContinuation { pendingReplyRegistration = $0 }
        }
    }

    func pauseNextReplyRegistration() { pausesNextReplyRegistration = true }

    func waitForPendingReplyRegistration() async {
        while pendingReplyRegistration == nil { await Task.yield() }
    }

    func finishPendingReplyRegistration() {
        let pending = pendingReplyRegistration
        pendingReplyRegistration = nil
        pending?.resume()
    }

    func unregisterReplyStream(_ subscriptionId: UUID) async {
        await withCheckedContinuation { replyTeardown = $0 }
    }

    func waitForReplyTeardown() async {
        while replyTeardown == nil { await Task.yield() }
    }

    func finishReplyTeardown() {
        let pending = replyTeardown
        replyTeardown = nil
        pending?.resume()
    }
}

private final class ControlledEventReference: RealmServiceEventReference, @unchecked Sendable {
    private struct State {
        var target: ActrBindings.ActrId
        var peer: ActrBindings.ActrId?
        var discoveryError: Error?
        var discovery: CheckedContinuation<ActrBindings.ActrId, Error>?
        var discoveryCount = 0
    }

    private let lock = NSLock()
    private var state: State

    init(target: ActrBindings.ActrId) {
        state = State(target: target)
    }

    var peer: ActrBindings.ActrId? {
        lock.lock()
        defer { lock.unlock() }
        return state.peer
    }

    private var discoveryCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return state.discoveryCount
    }

    func discoverService(serviceType: ActrBindings.ActrType) async throws -> ActrBindings.ActrId {
        try await withCheckedThrowingContinuation { continuation in
            lock.lock()
            state.discovery = continuation
            state.discoveryCount += 1
            lock.unlock()
        }
    }

    func waitForDiscovery(expected count: Int = 1) async {
        while discoveryCount < count { await Task.yield() }
    }

    func completeDiscovery() {
        lock.lock()
        let discovery = state.discovery
        let target = state.target
        let error = state.discoveryError
        state.discovery = nil
        lock.unlock()
        if let error {
            discovery?.resume(throwing: error)
        } else {
            discovery?.resume(returning: target)
        }
    }

    func setTarget(_ target: ActrBindings.ActrId) {
        lock.lock()
        state.target = target
        state.discoveryError = nil
        lock.unlock()
    }

    func failDiscovery(with error: Error) {
        lock.lock()
        state.discoveryError = error
        lock.unlock()
    }

    func setServiceEventPeer(peer: ActrBindings.ActrId?) {
        lock.lock()
        state.peer = peer
        lock.unlock()
    }
}

@MainActor
struct RealmServiceBindingLifecycleTests {
    @Test func immediateReplyResubscribeWaitsForNativeTeardown() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tab = UUID()
        let first = RealmServiceEventSubscription(id: UUID(), streamId: "reply")
        let second = RealmServiceEventSubscription(id: UUID(), streamId: "reply")
        bindings.attach(binding, to: tab)
        try await bindings.subscribe(first, tabId: tab)
        bindings.unsubscribe(first.id, tabId: tab)
        await binding.waitForReplyTeardown()

        let registration = Task { try await bindings.subscribe(second, tabId: tab) }
        await Task.yield()
        #expect(await binding.replyRegistrationCount == 1)
        await binding.finishReplyTeardown()
        try await registration.value
        #expect(await binding.replyRegistrationCount == 2)
    }

    @Test func replacingTheBindingRetiresTheOldReplyWithAnExplicitError() async throws {
        let bindings = RealmServiceBindings()
        let original = ControlledRealmServiceBinding()
        let replacement = ControlledRealmServiceBinding()
        let tab = UUID()
        let first = RealmServiceEventSubscription(id: UUID(), streamId: "reply")
        let (events, delivery) = AsyncStream<RealmServiceEvent>.makeStream()
        bindings.replyStreamHandler = { tabId, event in
            #expect(tabId == tab)
            delivery.yield(event)
            delivery.finish()
        }
        bindings.attach(original, to: tab)
        try await bindings.subscribe(first, tabId: tab)
        #expect(try await bindings.replaceConnection(original, with: replacement, tabId: tab) { true })
        var iterator = events.makeAsyncIterator()
        let event = try #require(await iterator.next())
        #expect(event.subscriptionId == first.id)
        #expect(event.failure?.code == "realm_service_peer_changed")
        await original.waitForReplyTeardown()
        await original.finishReplyTeardown()
        try await bindings.subscribe(.init(id: UUID(), streamId: "reply"), tabId: tab)
        #expect(await replacement.replyRegistrationCount == 1)
    }

    @Test func deliveryFailureUsesTheSequenceOfTheFrameItReplaces() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tab = UUID()
        let request = RealmServiceEventSubscription(id: UUID(), streamId: "reply")
        let failure = RealmServiceFailure(code: "realm_service_stream_delivery_failed", message: "Reply failed")
        bindings.attach(binding, to: tab)
        try await bindings.subscribe(request, tabId: tab)

        let event = try #require(bindings.retireReplyForFailure(
            failure, subscriptionId: request.id, expectedTab: tab, replacingSequence: 7
        ))
        #expect(event.sequence == 7)
        #expect(event.failure?.code == failure.code)
        await binding.waitForReplyTeardown()
        await binding.finishReplyTeardown()
    }

    @Test func cancelledReplyRegistrationStillUnregistersAfterNativeCompletion() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tab = UUID()
        let first = RealmServiceEventSubscription(id: UUID(), streamId: "reply")
        await binding.pauseNextReplyRegistration()
        bindings.attach(binding, to: tab)
        let pending = Task { try await bindings.subscribe(first, tabId: tab) }
        await binding.waitForPendingReplyRegistration()
        bindings.unsubscribe(first.id, tabId: tab)
        let replacement = Task {
            try await bindings.subscribe(.init(id: UUID(), streamId: "reply"), tabId: tab)
        }
        await binding.finishPendingReplyRegistration()
        await binding.waitForReplyTeardown()
        #expect(await binding.replyRegistrationCount == 1)
        await binding.finishReplyTeardown()
        await #expect(throws: CancellationError.self) { try await pending.value }
        try await replacement.value
        #expect(await binding.replyRegistrationCount == 2)
    }

    @Test func connectionReplacementPreservesSubscriptionsOnlyForTheCurrentNavigation() async throws {
        let bindings = RealmServiceBindings()
        let original = ControlledRealmServiceBinding()
        let replacement = ControlledRealmServiceBinding()
        await original.setCompletesSubscribeImmediately()
        await replacement.setCompletesSubscribeImmediately()
        let tabId = UUID()
        let subscriptionId = UUID()
        let event = "notes.changed"
        var payloads: [Data] = []
        bindings.attach(original, to: tabId)
        bindings.eventHandler = { receivedTab, received in
            #expect(receivedTab == tabId)
            #expect(received.subscriptionId == subscriptionId)
            payloads.append(received.payload)
        }
        try await bindings.subscribe(RealmServiceEventSubscription(id: subscriptionId, events: [event]), tabId: tabId)

        let stale = try await bindings.replaceConnection(original, with: replacement, tabId: tabId) { false }
        #expect(!stale)
        bindings.publish(bindingId: replacement.id, event: event, payload: Data([0]))
        bindings.publish(bindingId: original.id, event: event, payload: Data([1]))
        for _ in 0..<20 where payloads.isEmpty { await Task.yield() }
        #expect(payloads == [Data([1])])

        let current = try await bindings.replaceConnection(original, with: replacement, tabId: tabId) { true }
        #expect(current)
        bindings.publish(bindingId: original.id, event: event, payload: Data([0]))
        bindings.publish(bindingId: replacement.id, event: event, payload: Data([2]))
        for _ in 0..<20 where payloads.count < 2 { await Task.yield() }
        #expect(payloads == [Data([1]), Data([2])])
        bindings.remove(tabId)
    }

    @Test func publishesWhileSubscribeReplyIsPending() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let subscriptionId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { receivedTab, event in
            #expect(receivedTab == tabId)
            #expect(event.event == "notes.changed")
            delivered.append(event.subscriptionId)
        }
        let request = RealmServiceEventSubscription(
            id: subscriptionId, events: ["notes.changed"]
        )
        let subscribe = Task {
            try await bindings.subscribe(request, tabId: tabId)
        }
        await binding.waitUntilSubscribeStarts()

        bindings.publish(bindingId: binding.id, event: "notes.changed", payload: Data([1, 2, 3]))
        for _ in 0..<20 where delivered.isEmpty {
            await Task.yield()
        }
        #expect(delivered == [subscriptionId])

        await binding.completeSubscribe(with: .success(()))
        try await subscribe.value
        bindings.unsubscribe(subscriptionId, tabId: tabId)
        for _ in 0..<20 {
            if await binding.suspendCount == 1 { break }
            await Task.yield()
        }
        let suspendCount = await binding.suspendCount
        #expect(suspendCount == 1)
    }

    @Test func pendingUnsubscribeRollsBackEarlyRegistration() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let subscriptionId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { _, event in delivered.append(event.subscriptionId) }
        let request = RealmServiceEventSubscription(
            id: subscriptionId, events: ["notes.changed"]
        )
        let subscribe = Task {
            try await bindings.subscribe(request, tabId: tabId)
        }
        await binding.waitUntilSubscribeStarts()

        bindings.unsubscribe(subscriptionId, tabId: tabId)
        await binding.completeSubscribe(with: .success(()))
        do {
            try await subscribe.value
            Issue.record("A cancelled subscription must not complete successfully.")
        } catch is CancellationError {
            // Expected.
        }

        bindings.publish(bindingId: binding.id, event: "notes.changed", payload: Data())
        for _ in 0..<5 { await Task.yield() }
        #expect(delivered.isEmpty)
        let suspendCount = await binding.suspendCount
        #expect(suspendCount == 1)
    }

    @Test func immediateResubscribeKeepsTheNewEventPeer() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let firstId = UUID()
        let secondId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { _, event in delivered.append(event.subscriptionId) }
        await binding.setCompletesSubscribeImmediately()

        try await bindings.subscribe(
            RealmServiceEventSubscription(id: firstId, events: ["notes.changed"]),
            tabId: tabId
        )
        bindings.unsubscribe(firstId, tabId: tabId)
        try await bindings.subscribe(
            RealmServiceEventSubscription(id: secondId, events: ["notes.changed"]),
            tabId: tabId
        )

        bindings.publish(
            bindingId: binding.id, event: "notes.changed", payload: Data([1])
        )
        for _ in 0..<20 where delivered.isEmpty {
            await Task.yield()
        }
        #expect(delivered == [secondId])
        let suspendCount = await binding.suspendCount
        #expect(suspendCount == 0)
        bindings.remove(tabId)
    }

    @Test func cancellationFromAnotherTabCannotRemoveTheOwnerSubscription() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let subscriptionId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { _, event in delivered.append(event.subscriptionId) }
        await binding.setCompletesSubscribeImmediately()
        try await bindings.subscribe(
            RealmServiceEventSubscription(id: subscriptionId, events: ["notes.changed"]),
            tabId: tabId
        )

        bindings.unsubscribe(subscriptionId, tabId: UUID())
        bindings.publish(bindingId: binding.id, event: "notes.changed", payload: Data([1]))
        for _ in 0..<20 where delivered.isEmpty { await Task.yield() }
        #expect(delivered == [subscriptionId])
        let suspendCount = await binding.suspendCount
        #expect(suspendCount == 0)
    }

    @Test func rustCallbackCapturesOwnershipBeforeUnsubscribeAndResubscribe() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let oldId = UUID()
        let replacementId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { _, event in delivered.append(event.subscriptionId) }
        await binding.setCompletesSubscribeImmediately()
        try await bindings.subscribe(
            RealmServiceEventSubscription(id: oldId, events: ["notes.changed"]), tabId: tabId
        )

        // The synchronous Rust callback captures the old ID before the queued
        // MainActor delivery runs. Replacement on the same binding must not
        // inherit that event. Inject the same registry the test configured;
        // publishing through the shared singleton would bypass these handlers.
        let relay = RealmServiceEventRelay(bindingId: binding.id, registry: bindings)
        relay.onEvent(event: ActrBindings.ServiceEventBridge(
            event: "notes.changed", payload: Data([1])
        ))
        bindings.unsubscribe(oldId, tabId: tabId)
        try await bindings.subscribe(
            RealmServiceEventSubscription(id: replacementId, events: ["notes.changed"]),
            tabId: tabId
        )
        for _ in 0..<5 { await Task.yield() }
        #expect(delivered.isEmpty)

        relay.onEvent(event: ActrBindings.ServiceEventBridge(
            event: "notes.changed", payload: Data([2])
        ))
        for _ in 0..<20 where delivered.isEmpty { await Task.yield() }
        #expect(delivered == [replacementId])
    }

    @Test func rendererReplacementRetiresAnEstablishedSubscription() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let oldId = UUID()
        let recoveredId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { _, event in delivered.append(event.subscriptionId) }
        await binding.setCompletesSubscribeImmediately()
        try await bindings.subscribe(
            RealmServiceEventSubscription(id: oldId, events: ["notes.changed"]), tabId: tabId
        )

        // releaseRenderer(for:) and renderer termination both use this hook;
        // crash recovery then reuses the same tab ID with a new subscription.
        bindings.retireSubscriptions(for: tabId)
        bindings.publish(bindingId: binding.id, event: "notes.changed", payload: Data())
        for _ in 0..<5 { await Task.yield() }
        #expect(delivered.isEmpty)

        try await bindings.subscribe(
            RealmServiceEventSubscription(id: recoveredId, events: ["notes.changed"]), tabId: tabId
        )
        bindings.publish(bindingId: binding.id, event: "notes.changed", payload: Data())
        for _ in 0..<20 where delivered.isEmpty { await Task.yield() }
        #expect(delivered == [recoveredId])
    }

    @Test func rendererReplacementRetiresAPendingSubscription() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let oldId = UUID()
        let recoveredId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { _, event in delivered.append(event.subscriptionId) }
        let subscribe = Task {
            try await bindings.subscribe(
                RealmServiceEventSubscription(id: oldId, events: ["notes.changed"]), tabId: tabId
            )
        }
        await binding.waitUntilSubscribeStarts()

        bindings.retireSubscriptions(for: tabId)
        await binding.completeSubscribe(with: .success(()))
        do {
            try await subscribe.value
            Issue.record("A retired renderer's pending subscribe must not complete.")
        } catch is CancellationError {
            // Expected.
        }

        await binding.setCompletesSubscribeImmediately()
        try await bindings.subscribe(
            RealmServiceEventSubscription(id: recoveredId, events: ["notes.changed"]), tabId: tabId
        )
        bindings.publish(bindingId: binding.id, event: "notes.changed", payload: Data())
        for _ in 0..<20 where delivered.isEmpty { await Task.yield() }
        #expect(delivered == [recoveredId])
    }

    @Test func finalPendingRollbackSuspendsTheLatestSelectedPeer() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let firstId = UUID()
        let secondId = UUID()
        bindings.attach(binding, to: tabId)

        // A is pending at generation 1 while B selects generation 2.
        let first = Task {
            try await bindings.subscribe(
                RealmServiceEventSubscription(id: firstId, events: ["notes.changed"]), tabId: tabId
            )
        }
        await binding.waitUntilSubscribeStarts()
        await binding.setCompletesSubscribeImmediately()
        try await bindings.subscribe(
            RealmServiceEventSubscription(id: secondId, events: ["notes.changed"]), tabId: tabId
        )

        // B's unsubscribe does not suspend because A still occupies the table.
        bindings.unsubscribe(secondId, tabId: tabId)
        for _ in 0..<5 { await Task.yield() }
        var suspendCount = await binding.suspendCount
        #expect(suspendCount == 0)

        // A is rejected as superseded and removes the final table entry. Its
        // rollback must use B's latest generation, not A's stale generation.
        await binding.completeSubscribe(with: .failure(CancellationError()))
        do {
            try await first.value
            Issue.record("The superseded pending subscribe must fail.")
        } catch {
            // Expected.
        }
        for _ in 0..<20 {
            if await binding.suspendCount == 1 { break }
            await Task.yield()
        }
        suspendCount = await binding.suspendCount
        #expect(suspendCount == 1)
    }

    @Test func failedSubscribeDoesNotLeaveARoutableSubscription() async throws {
        let bindings = RealmServiceBindings()
        let binding = ControlledRealmServiceBinding()
        let tabId = UUID()
        let subscriptionId = UUID()
        var delivered: [UUID] = []
        bindings.attach(binding, to: tabId)
        bindings.eventHandler = { _, event in delivered.append(event.subscriptionId) }
        let request = RealmServiceEventSubscription(
            id: subscriptionId, events: ["notes.changed"]
        )
        let subscribe = Task {
            try await bindings.subscribe(request, tabId: tabId)
        }
        await binding.waitUntilSubscribeStarts()
        await binding.completeSubscribe(with: .failure(
            RealmServiceError(message: "subscribe failed")
        ))
        do {
            try await subscribe.value
            Issue.record("The controlled subscribe failure must propagate.")
        } catch {
            // Expected.
        }

        bindings.publish(bindingId: binding.id, event: "notes.changed", payload: Data())
        for _ in 0..<5 { await Task.yield() }
        #expect(delivered.isEmpty)
        let suspendCount = await binding.suspendCount
        #expect(suspendCount == 1)
    }

    @Test func olderSelectionCannotReplaceANewerEventPeer() async throws {
        let controller = RealmServiceEventPeerController()
        let oldTarget = ActrBindings.ActrId(realm: "realm@example.test", serialNumber: 1)
        let newTarget = ActrBindings.ActrId(realm: "realm@example.test", serialNumber: 2)
        let oldReference = ControlledEventReference(target: oldTarget)
        let newReference = ControlledEventReference(target: newTarget)

        try await controller.select(generation: 2, reference: newReference, target: newTarget)
        do {
            try await controller.select(generation: 1, reference: oldReference, target: oldTarget)
            Issue.record("An older selection must not commit its event peer.")
        } catch is CancellationError {
            // Expected.
        }
        #expect(oldReference.peer == nil)
        #expect(newReference.peer == newTarget)
        let selectedPeer = await controller.peer
        #expect(selectedPeer == newTarget)
    }

    @Test func failedReplacementAttachKeepsTheActiveEventPeerUntilCommit() async throws {
        let controller = RealmServiceEventPeerController()
        let originalTarget = ActrBindings.ActrId(realm: "realm@example.test", serialNumber: 1)
        let restartedTarget = ActrBindings.ActrId(realm: "realm@example.test", serialNumber: 2)
        let reference = ControlledEventReference(target: originalTarget)
        let serviceType = ActrBindings.ActrType(publisher: "pub", name: "svc", version: "1.0.0")
        try await controller.select(generation: 1, reference: reference, target: originalTarget)
        #expect(reference.peer == originalTarget)

        // This is the call(_:) path: strict rediscovery returns a restarted
        // Service with a new ActrId while the Front subscription stays alive.
        let activeGeneration = await controller.activeGeneration()
        let generation = try #require(activeGeneration)
        reference.setTarget(restartedTarget)
        let rediscovery = Task {
            try await controller.resolve(
                ifGeneration: generation, reference: reference, serviceType: serviceType
            )
        }
        await reference.waitForDiscovery()
        reference.completeDiscovery()
        let discovery = try await rediscovery.value
        #expect(discovery.target == restartedTarget)

        // Exercise the replacement-Attach branch itself. A failed Attach must
        // skip commit and preserve both the controller and Rust event router.
        do {
            _ = try await RealmServiceBinding.recoverDiscoveredConnection(
                currentTarget: originalTarget,
                discoveredTarget: discovery.target,
                retarget: { () async throws -> ActrBindings.ActrId in
                    throw RealmServiceError(message: "replacement Attach failed")
                },
                resume: { originalTarget },
                commit: { recovered in
                    await controller.commit(discovery, reference: reference, target: recovered)
                }
            )
            Issue.record("The controlled replacement Attach must fail.")
        } catch {
            // Expected.
        }
        #expect(reference.peer == originalTarget)
        var selectedPeer = await controller.peer
        #expect(selectedPeer == originalTarget)

        // Only a successfully established RuntimeConnection publishes B.
        let recovered = try await RealmServiceBinding.recoverDiscoveredConnection(
            currentTarget: originalTarget,
            discoveredTarget: discovery.target,
            retarget: { restartedTarget },
            resume: { originalTarget },
            commit: { recovered in
                await controller.commit(discovery, reference: reference, target: recovered)
            }
        )
        #expect(recovered == restartedTarget)
        #expect(reference.peer == restartedTarget)
        selectedPeer = await controller.peer
        #expect(selectedPeer == restartedTarget)

        // A delayed rediscovery from before the last unsubscribe must not
        // revive the peer, even though it still returns its RPC target.
        await controller.suspend(ifGeneration: 1)
        let staleRefresh = Task {
            try await controller.resolve(
                ifGeneration: generation, reference: reference, serviceType: serviceType
            )
        }
        await reference.waitForDiscovery(expected: 2)
        reference.completeDiscovery()
        let staleDiscovery = try await staleRefresh.value
        await controller.commit(staleDiscovery, reference: reference, target: staleDiscovery.target)
        #expect(reference.peer == nil)
    }

    @Test func olderRpcDiscoveryCannotRestoreARetiredServicePeer() async throws {
        let controller = RealmServiceEventPeerController()
        let oldTarget = ActrBindings.ActrId(realm: "realm@example.test", serialNumber: 1)
        let newTarget = ActrBindings.ActrId(realm: "realm@example.test", serialNumber: 2)
        let oldReference = ControlledEventReference(target: oldTarget)
        let newReference = ControlledEventReference(target: newTarget)
        let serviceType = ActrBindings.ActrType(publisher: "pub", name: "svc", version: "1.0.0")
        try await controller.select(generation: 1, reference: oldReference, target: oldTarget)
        let activeGeneration = await controller.activeGeneration()
        let generation = try #require(activeGeneration)

        let oldResolution = Task {
            try await controller.resolve(
                ifGeneration: generation, reference: oldReference, serviceType: serviceType
            )
        }
        await oldReference.waitForDiscovery()
        let newResolution = Task {
            try await controller.resolve(
                ifGeneration: generation, reference: newReference, serviceType: serviceType
            )
        }
        await newReference.waitForDiscovery()

        // The replacement Service is discovered first. When the older RPC
        // later returns the retired ID, it must not undo that committed peer.
        newReference.completeDiscovery()
        let resolvedNew = try await newResolution.value
        #expect(resolvedNew.target == newTarget)
        await controller.commit(resolvedNew, reference: newReference, target: newTarget)
        oldReference.completeDiscovery()
        let resolvedOld = try await oldResolution.value
        #expect(resolvedOld.target == oldTarget)
        await controller.commit(resolvedOld, reference: oldReference, target: oldTarget)
        #expect(oldReference.peer == oldTarget)
        #expect(newReference.peer == newTarget)
        let selectedPeer = await controller.peer
        #expect(selectedPeer == newTarget)
    }

    @Test func ambiguousServiceDiscoveryDoesNotReplaceAnEventPeer() async throws {
        let controller = RealmServiceEventPeerController()
        let originalTarget = ActrBindings.ActrId(realm: "realm@example.test", serialNumber: 1)
        let reference = ControlledEventReference(target: originalTarget)
        let serviceType = ActrBindings.ActrType(publisher: "pub", name: "svc", version: "1.0.0")
        let ambiguous = RealmServiceError(message: "Multiple Realm Services match the signed type.")

        // Establish a valid subscription, then make the next call's discovery
        // ambiguous. The previously trusted peer must remain unchanged.
        try await controller.select(generation: 1, reference: reference, target: originalTarget)
        #expect(reference.peer == originalTarget)

        let activeGeneration = await controller.activeGeneration()
        let generation = try #require(activeGeneration)
        let rediscovery = Task {
            try await controller.resolve(
                ifGeneration: generation, reference: reference, serviceType: serviceType
            )
        }
        await reference.waitForDiscovery()
        reference.failDiscovery(with: ambiguous)
        reference.completeDiscovery()
        do {
            _ = try await rediscovery.value
            Issue.record("Ambiguous Service rediscovery must fail.")
        } catch {
            // Expected.
        }
        #expect(reference.peer == originalTarget)
        let selectedPeer = await controller.peer
        #expect(selectedPeer == originalTarget)
    }
}
