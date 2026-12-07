import Foundation
import React
import UIKit

@objc(CapabilityPermission)
final class CapabilityPermissionModule: NSObject {
    private static var pendingPrompts = Set<String>()

    @objc(requestGrant:capability:)
    func requestGrant(_ tabId: String, capability: String) {
        DispatchQueue.main.async {
            guard let uuid = UUID(uuidString: tabId),
                  let viewModel = BrowserViewModel.active,
                  let tab = viewModel.tabs.first(where: { $0.id == uuid }),
                  Self.declarationCovers(capability, declarations: tab.permissions) else {
                return
            }

            let promptKey = "\(uuid.uuidString):\(capability)"
            guard !Self.pendingPrompts.contains(promptKey),
                  let presenter = Self.presenter() else {
                return
            }
            Self.pendingPrompts.insert(promptKey)

            let trimmedAppId = tab.appId?.trimmingCharacters(in: .whitespacesAndNewlines)
            let requester = (trimmedAppId?.isEmpty == false) ? trimmedAppId! : "this application"
            let alert = UIAlertController(
                title: "Allow \(requester) to use this capability?",
                message: "\(capability)\n\nThe application requested access while handling a user action.",
                preferredStyle: .alert
            )

            func complete(granted: Bool) {
                // The action handler runs before UIKit finishes dismissing the
                // alert. Commit afterwards so the resumed file picker has a
                // stable presenter.
                presenter.dismiss(animated: true) {
                    DispatchQueue.main.async {
                        viewModel.resolveCapabilityPermission(
                            tabId: uuid,
                            capability: capability,
                            granted: granted
                        )
                        // Let the published revision update the root view props
                        // before another request for this capability can prompt.
                        DispatchQueue.main.async {
                            Self.pendingPrompts.remove(promptKey)
                        }
                    }
                }
            }

            alert.addAction(UIAlertAction(title: "Allow for This Session", style: .default) { _ in
                complete(granted: true)
            })
            alert.addAction(UIAlertAction(title: "Deny", style: .destructive) { _ in
                complete(granted: false)
            })
            presenter.present(alert, animated: true)
        }
    }

    private static func declarationCovers(_ capability: String, declarations: [String]) -> Bool {
        declarations.contains { declaration in
            capability == declaration || capability.hasPrefix(declaration + ".")
        }
    }

    private static func presenter() -> UIViewController? {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let window = scenes.filter { $0.activationState == .foregroundActive }
            .flatMap(\.windows).first(where: \.isKeyWindow)
            ?? scenes.flatMap(\.windows).first(where: \.isKeyWindow)
        var controller = window?.rootViewController
        while let presented = controller?.presentedViewController {
            controller = presented
        }
        return controller
    }

    @objc static func requiresMainQueueSetup() -> Bool { false }
}
