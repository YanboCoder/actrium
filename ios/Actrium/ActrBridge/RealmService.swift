import Foundation
import React

/// iOS Realm Service React Native module. In-process counterpart of the macOS
/// ViewService module (macos/ActriumViewService/XPCNativeModules.swift): the JS
/// contract (`NativeModules.RealmService`, the `realmServiceEvent` event) is
/// identical, but the bindings run in this process, so calls hop straight to
/// `RealmServiceBindings` instead of crossing XPC.
///
/// Not ported from the macOS module: renderer file upload (`upload:request:`)
/// and ACTR Discovery (`discover`) — neither surface exists on iOS yet.
@objc(RealmService)
final class RealmService: RCTEventEmitter {
    private struct WeakModuleReference {
        weak var value: RealmService?
    }

    /// Per-tab module registry. Tabs sharing one fingerprint share one RN
    /// bridge; a single "last created wins" pointer would misroute events, so
    /// every JS call registers its module for its tab (the ActrBridge pattern).
    private static var instancesByTab: [String: WeakModuleReference] = [:]
    private static let registryLock = NSLock()
    /// Last-created module, kept as the fallback route for tabs that never
    /// issued a call (or whose module was deallocated).
    private static weak var activeInstance: RealmService?

    private var hasListeners = false

    override init() {
        super.init()
        Self.registryLock.lock()
        Self.activeInstance = self
        Self.registryLock.unlock()
    }

    // MARK: - Event emission (wired from BrowserViewModel.init)

    /// A Service event for a tab's declared event subscription. Field-for-field
    /// identical to the macOS module's `emit(_:tabId:)`.
    static func emit(_ event: RealmServiceEvent, tabId: String) {
        DispatchQueue.main.async {
            guard let instance = module(forTab: tabId), instance.hasListeners else { return }
            instance.sendEvent(withName: "realmServiceEvent", body: [
                "tabId": tabId,
                "subscriptionId": event.subscriptionId.uuidString,
                "event": event.event,
                "payloadBase64": event.payload.base64EncodedString(),
            ])
        }
    }

    /// One DataStream reply chunk (or its terminal failure). The binding hands
    /// reply chunks over as `RealmServiceEvent` with `event` carrying the
    /// stream ID, matching the macOS `emitReplyChunk(_:tabId:)` body.
    static func emitReply(_ event: RealmServiceEvent, tabId: String) {
        DispatchQueue.main.async {
            guard let instance = module(forTab: tabId), instance.hasListeners else { return }
            var body: [String: Any] = [
                "tabId": tabId,
                "subscriptionId": event.subscriptionId.uuidString,
                "streamId": event.event,
                "sequence": String(event.sequence),
                "payloadBase64": event.payload.base64EncodedString(),
            ]
            if let failure = event.failure {
                body["error"] = failure.message
                body["errorCode"] = failure.code
            }
            instance.sendEvent(withName: "realmServiceEvent", body: body)
        }
    }

    /// The module owning the given tab, falling back to the last-created
    /// module when the tab is not registered.
    private static func module(forTab tabId: String) -> RealmService? {
        registryLock.lock()
        let registered = instancesByTab[tabId]?.value
        if instancesByTab[tabId] != nil && registered == nil {
            // Lazy cleanup of stale weak entries.
            instancesByTab.removeValue(forKey: tabId)
        }
        let fallback = activeInstance
        registryLock.unlock()
        return registered ?? fallback
    }

    private static func register(_ module: RealmService, forTab tabId: String) {
        registryLock.lock()
        instancesByTab[tabId] = WeakModuleReference(value: module)
        registryLock.unlock()
    }

    // MARK: - RCTEventEmitter

    override func startObserving() {
        hasListeners = true
    }

    override func stopObserving() {
        hasListeners = false
    }

    @objc override static func requiresMainQueueSetup() -> Bool {
        true
    }

    override func supportedEvents() -> [String] {
        ["realmServiceEvent"]
    }

    // MARK: - Bridge methods

    @objc(call:route:payloadBase64:timeoutMs:resolver:rejecter:)
    func call(
        _ tabId: String,
        route: String,
        payloadBase64: String,
        timeoutMs: NSNumber,
        resolver resolve: @escaping RCTPromiseResolveBlock,
        rejecter reject: @escaping RCTPromiseRejectBlock
    ) {
        guard let tabUUID = UUID(uuidString: tabId),
              let payload = Data(base64Encoded: payloadBase64),
              (1 ... 300_000).contains(timeoutMs.intValue) else {
            reject("invalid_service_call", "Invalid Service call arguments.", nil)
            return
        }
        Self.register(self, forTab: tabId)
        let request = RealmServiceCall(route: route, payload: payload, timeoutMs: Int64(timeoutMs.intValue))
        Task { @MainActor in
            do {
                let data = try await RealmServiceBindings.shared.call(request, tabId: tabUUID)
                resolve(["payloadBase64": data.base64EncodedString()])
            } catch let failure as RealmServiceFailure {
                reject(failure.code, failure.message, nil)
            } catch {
                reject("realm_service_call_failed", error.localizedDescription, error)
            }
        }
    }

    @objc(subscribeServiceEvents:events:resolver:rejecter:)
    func subscribeServiceEvents(
        _ tabId: String,
        events: [String],
        resolver resolve: @escaping RCTPromiseResolveBlock,
        rejecter reject: @escaping RCTPromiseRejectBlock
    ) {
        guard let tabUUID = UUID(uuidString: tabId),
              !events.isEmpty, events.allSatisfy({ !$0.isEmpty }) else {
            reject("invalid_service_event", "A Service event subscription needs declared event names.", nil)
            return
        }
        Self.register(self, forTab: tabId)
        subscribe(tabId: tabUUID, subscription: RealmServiceEventSubscription(events: events),
                  resolve: resolve, reject: reject)
    }

    @objc(subscribeServiceStream:streamId:resolver:rejecter:)
    func subscribeServiceStream(
        _ tabId: String,
        streamId: String,
        resolver resolve: @escaping RCTPromiseResolveBlock,
        rejecter reject: @escaping RCTPromiseRejectBlock
    ) {
        guard let tabUUID = UUID(uuidString: tabId),
              RealmServiceEventSubscription.isValidStreamID(streamId) else {
            reject("invalid_service_stream_id", "Invalid Service DataStream ID.", nil)
            return
        }
        Self.register(self, forTab: tabId)
        subscribe(tabId: tabUUID, subscription: RealmServiceEventSubscription(events: [], streamId: streamId),
                  resolve: resolve, reject: reject)
    }

    private func subscribe(
        tabId: UUID,
        subscription: RealmServiceEventSubscription,
        resolve: @escaping RCTPromiseResolveBlock,
        reject: @escaping RCTPromiseRejectBlock
    ) {
        Task { @MainActor in
            do {
                try await RealmServiceBindings.shared.subscribe(subscription, tabId: tabId)
                resolve(subscription.id.uuidString)
            } catch let failure as RealmServiceFailure {
                reject(failure.code, failure.message, nil)
            } catch {
                reject("realm_service_subscribe_failed", error.localizedDescription, error)
            }
        }
    }

    @objc(unsubscribeServiceEvents:subscriptionId:)
    func unsubscribeServiceEvents(_ tabId: String, subscriptionId: String) {
        // Unsubscribe is best-effort: the JS cleanup path must not fail on a
        // stale or malformed ID, so unparseable input is dropped silently.
        guard let tabUUID = UUID(uuidString: tabId),
              let subscriptionUUID = UUID(uuidString: subscriptionId) else { return }
        Task { @MainActor in
            RealmServiceBindings.shared.unsubscribe(subscriptionUUID, tabId: tabUUID)
        }
    }
}
