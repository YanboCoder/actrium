import Foundation
import ActriumCore

extension String {
    /// Stable content fingerprint used to identify equivalent runtime bundles.
    var stableHash: String {
        stableContentFingerprint(input: self)
    }
}

extension Tab {
    /// Fingerprint identifying which RN runtime instance hosts this tab.
    ///
    /// Mirrors the macOS `bundleFingerprint` derivation, with one difference:
    /// iOS has no empty-RN path, so tabs without any script identity fall back
    /// to an app-scoped fingerprint instead of `nil`. Web tabs (http/https)
    /// never reach the RN pool and keep the WKWebView path.
    var runtimeFingerprint: String {
        // System pages share one canonical instance after pool normalization.
        if let systemType = systemTabType {
            return "system.\(systemType.rawValue)"
        }

        // Prefer the unifiedScript hash as the fingerprint.
        if let script = unifiedScript {
            return "script.\(script.stableHash)"
        }

        // Legacy fallback: use leftPanelScript or guestScript.
        if let script = leftPanelScript ?? guestScript {
            return "legacy.\(script.stableHash)"
        }

        // contractName identifies Host/Guest compatibility, not the
        // application; only used when no script content exists.
        if let name = contractName {
            return "contract.\(name)"
        }

        return "app.\(appId ?? id.uuidString)"
    }
}
