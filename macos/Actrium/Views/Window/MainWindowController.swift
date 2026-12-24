import AppKit
import SwiftUI
import Combine

// MARK: - Compact Toolbar Window

/// The compact toolbar owns pointer gestures; only its explicit chrome mask
/// can start a window move.
final class ActriumWindow: NSWindow {
    weak var toolbarInteraction: ToolbarTabInteractionCoordinator?
    var activeTabIDProvider: (() -> UUID?)?

    func performExplicitWindowDrag(with event: NSEvent) {
        guard event.type == .leftMouseDown else { return }
        let wasMovable = isMovable
        isMovable = true
        defer { isMovable = wasMovable }
        performDrag(with: event)
    }

    override func sendEvent(_ event: NSEvent) {
        super.sendEvent(event)
        guard event.type == .leftMouseUp else { return }
        toolbarInteraction?.pointerSequenceEnded(activeTabID: activeTabIDProvider?())
    }

    // MARK: - Classic (TextKit 1) field editor

    /// Shared TextKit 1 editor for AppKit text fields in this window.
    ///
    /// On macOS 26 the system field editor uses TextKit 2, and a second
    /// mouse-down in a single-line, horizontally scrolling field editor (the
    /// address bar) hangs forever in
    /// `NSTextLayoutManager.enumerateTextLayoutFragmentsFromLocation`: TextKit 2's
    /// lazy layout enumeration never converges for that geometry.
    private lazy var classicFieldEditor: NSTextView = {
        let storage = NSTextStorage()
        let layoutManager = NSLayoutManager()
        let container = NSTextContainer()
        storage.addLayoutManager(layoutManager)
        layoutManager.addTextContainer(container)
        let editor = NSTextView(frame: .zero, textContainer: container)
        editor.isFieldEditor = true
        return editor
    }()

    override func fieldEditor(_ createFlag: Bool, for object: Any?) -> NSText? {
        // Only AppKit text fields get the TextKit 1 editor. SwiftUI's
        // `AppKitTextField` force-casts the window's field editor to its
        // private `_SystemTextFieldFieldEditor`, so it must keep the system
        // editor; anything else (theme widgets, scrollers, …) is left
        // untouched as well.
        guard let object, object is NSTextField,
              !String(reflecting: type(of: object)).hasPrefix("SwiftUI.") else {
            return super.fieldEditor(createFlag, for: object)
        }
        return classicFieldEditor
    }
}

/// Main window controller - manages window chrome with self-drawn toolbar
final class MainWindowController: NSWindowController, NSWindowDelegate {

    // MARK: - Properties

    let viewModel: BrowserViewModel  // Public for AppDelegate access
    private let historyVM: HistoryViewModel
    private let bookmarkVM: BookmarkViewModel

    private var rootViewController: RootContentViewController!
    private let toolbarInteraction = ToolbarTabInteractionCoordinator()
    private var cancellables = Set<AnyCancellable>()
    private var fullScreenTitleLabel: NSTextField?
    private let fullScreenTrafficLightLeftInset: CGFloat = 18
    private let fullScreenTrafficLightGap: CGFloat = 9
    private let fullScreenTrafficLightVerticalNudge: CGFloat = 2
    private let fullScreenTitleGapAfterTrafficLights: CGFloat = 12
    private let fullScreenTitleFontSize: CGFloat = 12
    private let fullScreenTitleLineHeight: CGFloat = 22
    private let fullScreenTitleVerticalOffset: CGFloat = 3

    // MARK: - Initialization

    init(viewModel: BrowserViewModel, historyVM: HistoryViewModel, bookmarkVM: BookmarkViewModel) {
        self.viewModel = viewModel
        self.historyVM = historyVM
        self.bookmarkVM = bookmarkVM

        // Create window with transparent titlebar
        let window = ActriumWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1200, height: 800),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )

        super.init(window: window)

        window.toolbarInteraction = toolbarInteraction
        window.activeTabIDProvider = { [weak viewModel] in viewModel?.currentTabId }
        viewModel.onRequestWindowClose = { [weak self] in
            self?.window?.performClose(nil)
        }

        configureWindow(window)
        setupContentViewController()
        bindWindowTitle()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }


    // MARK: - Window Configuration

    private func configureWindow(_ window: NSWindow) {
        window.delegate = self

        // Transparent titlebar - traffic lights float over content
        window.titlebarAppearsTransparent = true
        window.titleVisibility = .hidden
        window.title = resolvedWindowTitle()
        window.backgroundColor = .clear
        window.isMovable = false
        window.isMovableByWindowBackground = false

        // Hide titlebar separator line
        window.titlebarSeparatorStyle = .none

        // No system toolbar - we draw our own
        window.toolbar = nil

        // Use native fullscreen so macOS can place window in a dedicated Space/Desktop.
        var behavior = window.collectionBehavior
        behavior.remove([.fullScreenNone, .fullScreenDisallowsTiling])
        behavior.insert([.fullScreenPrimary, .fullScreenAllowsTiling])
        window.collectionBehavior = behavior

        // Minimum size
        window.minSize = NSSize(width: 640, height: 480)

        // Center on screen
        window.center()
    }

    func toggleNativeFullScreen() {
        guard let window else { return }
        window.toggleFullScreen(nil)
    }

    private func bindWindowTitle() {
        Publishers.CombineLatest(viewModel.$tabs, viewModel.$currentTabId)
            .receive(on: RunLoop.main)
            .sink { [weak self] _, _ in
                guard let self else { return }
                let title = self.resolvedWindowTitle()
                self.window?.title = title
                guard self.window?.styleMask.contains(.fullScreen) == true else { return }
                self.fullScreenTitleLabel?.stringValue = title
                self.updateFullScreenLeftAlignedTitleFrame()
            }
            .store(in: &cancellables)
    }

    private func resolvedWindowTitle() -> String {
        guard let tab = viewModel.currentTab else { return "Actrium" }
        let title = tab.title.trimmingCharacters(in: .whitespacesAndNewlines)
        return title.isEmpty ? "New Tab" : title
    }

    // MARK: - Content Setup

    private func setupContentViewController() {
        guard let window = window else { return }

        // Create root content view controller with 4px edge inset
        rootViewController = RootContentViewController(
            viewModel: viewModel,
            historyVM: historyVM,
            bookmarkVM: bookmarkVM,
            toolbarInteraction: toolbarInteraction
        )

        // Set as window's content view controller
        window.contentViewController = rootViewController
        rootViewController?.updateWindowFullScreenState(window.styleMask.contains(.fullScreen))
    }

    // MARK: - Public Methods

    func showWindow() {
        window?.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    // MARK: - NSWindowDelegate

    func window(
        _ window: NSWindow,
        willUseFullScreenPresentationOptions proposedOptions: NSApplication.PresentationOptions
    ) -> NSApplication.PresentationOptions {
        // Keep native fullscreen behavior while ensuring menu bar / Dock auto-hide.
        proposedOptions.union([.autoHideMenuBar, .autoHideDock])
    }

    func windowWillEnterFullScreen(_ notification: Notification) {
        guard let window else { return }
        window.title = resolvedWindowTitle()
        window.titlebarAppearsTransparent = false
        window.titleVisibility = .hidden
        rootViewController?.updateWindowFullScreenState(true)
        rootViewController?.view.needsLayout = true
    }

    func windowWillExitFullScreen(_ notification: Notification) {
        removeFullScreenLeftAlignedTitle()
        window?.titleVisibility = .hidden
        window?.titlebarAppearsTransparent = true
        rootViewController?.updateWindowFullScreenState(false)
        rootViewController?.view.needsLayout = true
    }

    func windowDidEnterFullScreen(_ notification: Notification) {
        rootViewController?.view.layoutSubtreeIfNeeded()
        rootViewController?.updateWindowFullScreenState(true)
        ensureFullScreenLeftAlignedTitle()
        updateFullScreenLeftAlignedTitleFrame()
        rootViewController?.view.needsLayout = true
    }

    func windowDidExitFullScreen(_ notification: Notification) {
        removeFullScreenLeftAlignedTitle()
        rootViewController?.updateWindowFullScreenState(false)
        rootViewController?.view.needsLayout = true
    }

    func windowDidResize(_ notification: Notification) {
        updateFullScreenLeftAlignedTitleFrame()
    }

    /// Called from windowWillClose so the app delegate can drop this
    /// controller and hand off session ownership. A closure (not
    /// NSApp.delegate) so tests can drive the close lifecycle directly.
    var onWindowClosed: ((MainWindowController) -> Void)?

    func windowWillClose(_ notification: Notification) {
        viewModel.releaseRuntimeForWindowClose()
        onWindowClosed?(self)
    }

    func windowDidBecomeKey(_ notification: Notification) {
        // Update DevTools reference
        DevToolsManager.shared.activeBrowserViewModel = viewModel
    }

    private func ensureFullScreenLeftAlignedTitle() {
        guard let window else { return }
        guard window.styleMask.contains(.fullScreen) else { return }
        guard let closeButton = window.standardWindowButton(.closeButton) else { return }
        guard let titlebarView = closeButton.superview else { return }

        let label: NSTextField
        if let existing = fullScreenTitleLabel {
            label = existing
        } else {
            let created = NSTextField(labelWithString: "")
            created.translatesAutoresizingMaskIntoConstraints = false
            created.lineBreakMode = .byTruncatingTail
            created.maximumNumberOfLines = 1
            created.font = NSFont.systemFont(ofSize: fullScreenTitleFontSize, weight: .medium)
            created.textColor = NSColor.labelColor.withAlphaComponent(0.9)
            created.alignment = .left
            fullScreenTitleLabel = created
            label = created
        }

        label.stringValue = resolvedWindowTitle()
        label.translatesAutoresizingMaskIntoConstraints = true
        if label.superview !== titlebarView {
            label.removeFromSuperview()
            titlebarView.addSubview(label)
        }
    }

    private func updateFullScreenLeftAlignedTitleFrame() {
        guard let window else { return }
        guard window.styleMask.contains(.fullScreen) else { return }
        guard let label = fullScreenTitleLabel else { return }
        guard let closeButton = window.standardWindowButton(.closeButton) else { return }
        guard let titlebarView = closeButton.superview else { return }

        if label.superview !== titlebarView {
            label.removeFromSuperview()
            titlebarView.addSubview(label)
        }

        let trafficLightsRightEdge = layoutFullScreenTrafficLights(in: titlebarView, window: window)
        let rightPadding: CGFloat = 16
        let x = trafficLightsRightEdge + fullScreenTitleGapAfterTrafficLights
        let availableWidth = max(80, titlebarView.bounds.width - x - rightPadding)
        let height: CGFloat = min(fullScreenTitleLineHeight, max(16, titlebarView.bounds.height - 2))
        let centeredY = floor((titlebarView.bounds.height - height) / 2)
        let y = titlebarView.isFlipped
            ? (centeredY + fullScreenTitleVerticalOffset)
            : (centeredY - fullScreenTitleVerticalOffset)
        label.frame = NSRect(x: x, y: y, width: availableWidth, height: height)
    }

    private func removeFullScreenLeftAlignedTitle() {
        guard let label = fullScreenTitleLabel else { return }
        label.removeFromSuperview()
    }

    @discardableResult
    private func layoutFullScreenTrafficLights(in titlebarView: NSView, window: NSWindow) -> CGFloat {
        let buttonTypes: [NSWindow.ButtonType] = [.closeButton, .miniaturizeButton, .zoomButton]
        let buttons = buttonTypes.compactMap { window.standardWindowButton($0) }
        guard !buttons.isEmpty else { return fullScreenTrafficLightLeftInset + 44 }

        let fallbackY = max(0, (titlebarView.bounds.height - 14) / 2)
        var x = fullScreenTrafficLightLeftInset
        var rightEdge = fullScreenTrafficLightLeftInset
        for button in buttons {
            button.translatesAutoresizingMaskIntoConstraints = true
            if button.superview !== titlebarView {
                button.removeFromSuperview()
                titlebarView.addSubview(button)
            }
            let size = button.frame.size == .zero ? button.fittingSize : button.frame.size
            let width = max(size.width, 12)
            let centeredY = floor((titlebarView.bounds.height - max(size.height, 12)) / 2)
            let baseY = centeredY.isFinite ? centeredY : fallbackY
            let y = titlebarView.isFlipped
                ? (baseY - fullScreenTrafficLightVerticalNudge)
                : (baseY + fullScreenTrafficLightVerticalNudge)
            button.setFrameOrigin(NSPoint(x: x, y: y))
            rightEdge = max(rightEdge, x + width)
            x += width + fullScreenTrafficLightGap
        }
        return rightEdge
    }
}
