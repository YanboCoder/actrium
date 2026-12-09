import AppKit

func extendMultiClickSelection(from start: NSRange, to target: NSRange, at index: Int) -> (range: NSRange, anchor: Int) {
    (NSUnionRange(start, target), index < start.location ? start.upperBound : start.location)
}

/// AppKit cannot track the real pointer over an offscreen window. Use the
/// renderer's hit path and dispatch transitions to the interested Fabric views.
@MainActor
final class RendererHoverTracking {
    private final class Target {
        weak var view: NSView?
        init(_ view: NSView) { self.view = view }
    }

    private let tracksHover: (NSView) -> Bool
    private var targets: [Target] = []

    init(tracksHover: @escaping (NSView) -> Bool) {
        self.tracksHover = tracksHover
    }

    func update(hitView: NSView?, windowNumber: Int, location: NSPoint) {
        let previous = targets.compactMap(\.view)
        let next = sequence(first: hitView, next: { $0?.superview })
            .prefix(while: { $0 != nil }).compactMap { $0 }
            .filter(tracksHover)
        let oldIDs = Set(previous.map(ObjectIdentifier.init))
        let newIDs = Set(next.map(ObjectIdentifier.init))
        guard oldIDs != newIDs else { return }
        targets = next.map(Target.init)

        send(.mouseExited, to: previous.filter { !newIDs.contains(ObjectIdentifier($0)) },
             windowNumber: windowNumber, location: location)
        send(.mouseEntered, to: next.reversed().filter { !oldIDs.contains(ObjectIdentifier($0)) },
             windowNumber: windowNumber, location: location)
    }

    private func send(_ type: NSEvent.EventType, to views: [NSView], windowNumber: Int, location: NSPoint) {
        guard !views.isEmpty, let event = NSEvent.enterExitEvent(
            with: type, location: location, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: windowNumber, context: nil, eventNumber: 0, trackingNumber: 0, userData: nil
        ) else { return }
        for view in views {
            if type == .mouseEntered { view.mouseEntered(with: event) }
            else { view.mouseExited(with: event) }
        }
    }
}

/// The offscreen window does not dispatch synthetic events to gesture recognizers.
/// Keep the original hit path for the lifetime of each physical press.
@MainActor
final class RendererMouseTracking {
    private var pressed: [UInt32: [NSGestureRecognizer]] = [:]

    func begin(_ event: NSEvent, button: UInt32, recognizers: [NSGestureRecognizer]) {
        cancel(button: button)
        pressed[button] = recognizers
        forward(event, to: recognizers)
    }

    func drag(_ event: NSEvent, button: UInt32) -> Bool {
        guard let recognizers = pressed[button] else { return false }
        forward(event, to: recognizers)
        return true
    }

    func end(_ event: NSEvent, button: UInt32) {
        guard let recognizers = pressed.removeValue(forKey: button) else { return }
        forward(event, to: recognizers)
    }

    func cancel(button: UInt32) {
        guard let recognizers = pressed.removeValue(forKey: button) else { return }
        for recognizer in recognizers { recognizer.reset() }
    }

    func cancel() {
        let recognizers = Set(pressed.values.joined())
        pressed.removeAll()
        for recognizer in recognizers { recognizer.reset() }
    }

    private func forward(_ event: NSEvent, to recognizers: [NSGestureRecognizer]) {
        for recognizer in recognizers {
            switch event.type {
            case .leftMouseDown: recognizer.mouseDown(with: event)
            case .rightMouseDown: recognizer.rightMouseDown(with: event)
            case .otherMouseDown: recognizer.otherMouseDown(with: event)
            case .leftMouseDragged: recognizer.mouseDragged(with: event)
            case .rightMouseDragged: recognizer.rightMouseDragged(with: event)
            case .otherMouseDragged: recognizer.otherMouseDragged(with: event)
            case .leftMouseUp: recognizer.mouseUp(with: event)
            case .rightMouseUp: recognizer.rightMouseUp(with: event)
            case .otherMouseUp: recognizer.otherMouseUp(with: event)
            default: break
            }
        }
    }
}

/// Native controls in the offscreen window cannot track a Host mouse press.
@MainActor
final class RendererScrollerTracking {
    private struct Drag {
        let scroller: NSScroller
        let vertical: Bool
        let origin: NSPoint
        let start: CGFloat
        let travel: CGFloat
    }

    private weak var scrollView: NSScrollView?
    private var drag: Drag?

    func begin(at point: NSPoint, hitView: NSView?) -> Bool {
        cancel()
        guard let scroller = hitView as? NSScroller, scroller.isEnabled,
              let scroll = scroller.superview as? NSScrollView else { return false }
        let vertical = scroll.verticalScroller === scroller
        guard vertical || scroll.horizontalScroller === scroller else { return false }
        let clip = scroll.contentView
        let part = scroller.testPart(point)
        switch part {
        case .knob:
            let track = scroller.rect(for: .knobSlot)
            let knob = scroller.rect(for: .knob)
            let travel = extent(track, vertical) - extent(knob, vertical)
            guard travel > 0 else { return false }
            drag = Drag(scroller: scroller, vertical: vertical, origin: clip.bounds.origin,
                        start: coordinate(point, in: scroller, vertical: vertical), travel: travel)
        case .decrementPage, .incrementPage:
            let distance = extent(clip.bounds, vertical) * (part == .incrementPage ? 1 : -1)
            move(scroll, from: clip.bounds.origin, by: distance, vertical: vertical)
        default:
            return false
        }
        scrollView = scroll
        return true
    }

    func drag(to point: NSPoint) -> Bool {
        guard let scrollView else { return false }
        if let drag, drag.scroller.superview === scrollView {
            let clip = scrollView.contentView
            let range = extent(clip.documentRect, drag.vertical) - extent(clip.bounds, drag.vertical)
            let distance = coordinate(point, in: drag.scroller, vertical: drag.vertical) - drag.start
            move(scrollView, from: drag.origin, by: distance * max(0, range) / drag.travel, vertical: drag.vertical)
        }
        return true
    }

    func end() -> Bool {
        let active = scrollView != nil
        cancel()
        return active
    }

    func cancel() {
        scrollView = nil
        drag = nil
    }

    private func coordinate(_ point: NSPoint, in scroller: NSScroller, vertical: Bool) -> CGFloat {
        let local = scroller.convert(point, from: nil)
        return vertical ? (scroller.isFlipped ? local.y : -local.y) : local.x
    }

    private func extent(_ rect: NSRect, _ vertical: Bool) -> CGFloat {
        vertical ? rect.height : rect.width
    }

    private func move(_ scroll: NSScrollView, from origin: NSPoint, by distance: CGFloat, vertical: Bool) {
        let clip = scroll.contentView
        var bounds = clip.bounds
        bounds.origin = origin
        if vertical {
            bounds.origin.y += clip.isFlipped ? distance : -distance
        } else {
            bounds.origin.x += distance
        }
        clip.scroll(to: clip.constrainBoundsRect(bounds).origin)
        scroll.reflectScrolledClipView(clip)
    }
}
