import Foundation
import React
import React_RCTAppDelegate

/// Per-bridge heartbeat endpoint. The bridge is weak, and only its identity
/// crosses to the main queue; no global tab ID is used for routing.
@objc(RuntimeWatchdog)
final class RuntimeWatchdog: NSObject {
    @objc weak var bridge: RCTBridge?

    @objc
    func heartbeat() {
        guard let bridge else { return }
        let identity = ObjectIdentifier(bridge)
        DispatchQueue.main.async {
            RuntimeInstancePool.shared.recordHeartbeat(bridgeIdentity: identity)
        }
    }

    @objc
    static func requiresMainQueueSetup() -> Bool {
        false
    }

    @objc
    static func moduleName() -> String! {
        "RuntimeWatchdog"
    }
}
