import AppKit

@MainActor
private final class Recorder: NSGestureRecognizer {
    var received: [NSEvent.EventType] = []
    var cancellations = 0
    override func mouseDown(with event: NSEvent) { received.append(event.type) }
    override func mouseDragged(with event: NSEvent) { received.append(event.type) }
    override func mouseUp(with event: NSEvent) { received.append(event.type) }
    override func rightMouseDown(with event: NSEvent) { received.append(event.type) }
    override func rightMouseDragged(with event: NSEvent) { received.append(event.type) }
    override func reset() { cancellations += 1 }
}

@MainActor
private final class HoverRecorder: NSView {
    var received: [NSEvent.EventType] = []
    override func mouseEntered(with event: NSEvent) { received.append(event.type) }
    override func mouseExited(with event: NSEvent) { received.append(event.type) }
}

@MainActor
private final class ScrollDocument: NSView {
    override var isFlipped: Bool { true }
}

@main
struct RendererMouseTrackingRegression {
    @MainActor
    static func main() {
        func event(_ type: NSEvent.EventType) -> NSEvent {
            NSEvent.mouseEvent(with: type, location: .zero, modifierFlags: [], timestamp: 0,
                               windowNumber: 0, context: nil, eventNumber: 1, clickCount: 1, pressure: 1)!
        }
        let tracking = RendererMouseTracking()
        let text = Recorder()
        let other = Recorder()
        tracking.begin(event(.leftMouseDown), button: 0, recognizers: [text])
        tracking.begin(event(.rightMouseDown), button: 1, recognizers: [other])
        precondition(tracking.drag(event(.leftMouseDragged), button: 0))
        precondition(tracking.drag(event(.rightMouseDragged), button: 1))
        tracking.end(event(.leftMouseUp), button: 0)
        precondition(text.received == [.leftMouseDown, .leftMouseDragged, .leftMouseUp])
        precondition(other.received == [.rightMouseDown, .rightMouseDragged])
        precondition(!tracking.drag(event(.leftMouseDragged), button: 0))
        tracking.cancel()
        precondition(other.cancellations == 1 && text.cancellations == 0)
        precondition(!tracking.drag(event(.rightMouseDragged), button: 1))

        let replacement = Recorder()
        tracking.begin(event(.leftMouseDown), button: 0, recognizers: [text])
        tracking.begin(event(.rightMouseDown), button: 1, recognizers: [other])
        tracking.begin(event(.leftMouseDown), button: 0, recognizers: [replacement])
        precondition(text.cancellations == 1, "The previous press must reset before it is replaced")
        precondition(other.cancellations == 1, "A different button must keep its press")
        precondition(tracking.drag(event(.leftMouseDragged), button: 0))
        tracking.end(event(.leftMouseUp), button: 0)
        precondition(replacement.received == [.leftMouseDown, .leftMouseDragged, .leftMouseUp])
        tracking.cancel(button: 1)
        precondition(other.cancellations == 2)
        precondition(!tracking.drag(event(.rightMouseDragged), button: 1))
        checkMultiClickDrag()
        checkHoverTransitions()
        checkScrollbarTracking(.legacy)
        checkScrollbarTracking(.overlay)
    }

    @MainActor
    private static func checkScrollbarTracking(_ style: NSScroller.Style) {
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 300))
        scroll.scrollerStyle = style
        scroll.hasVerticalScroller = true
        scroll.documentView = ScrollDocument(frame: NSRect(x: 0, y: 0, width: 270, height: 900))
        scroll.tile()
        scroll.reflectScrolledClipView(scroll.contentView)
        let scroller = scroll.verticalScroller!
        let knob = scroller.rect(for: .knob)
        let slot = scroller.rect(for: .knobSlot)
        let start = scroller.convert(NSPoint(x: knob.midX, y: knob.midY), to: nil)
        let endY = scroller.isFlipped ? slot.maxY + 20 : slot.minY - 20
        let end = scroller.convert(NSPoint(x: knob.midX, y: endY), to: nil)
        let tracking = RendererScrollerTracking()

        precondition(!tracking.begin(at: start, hitView: scroll.documentView))
        precondition(tracking.begin(at: start, hitView: scroller))
        precondition(tracking.drag(to: end))
        precondition(abs(scroll.contentView.bounds.minY - 600) < 1)
        precondition(abs(scroller.doubleValue - 1) < 0.01)
        precondition(tracking.end() && !tracking.drag(to: start))

        let earlierY = scroller.isFlipped ? slot.minY + 4 : slot.maxY - 4
        let earlier = scroller.convert(NSPoint(x: slot.midX, y: earlierY), to: nil)
        precondition(tracking.begin(at: earlier, hitView: scroller))
        precondition(scroll.contentView.bounds.minY < 600)
        let afterClick = scroll.contentView.bounds.minY
        precondition(tracking.drag(to: end) && scroll.contentView.bounds.minY == afterClick)
        tracking.cancel()
        precondition(!tracking.end())
    }

    @MainActor
    private static func checkHoverTransitions() {
        let tracking = RendererHoverTracking(tracksHover: { $0 is HoverRecorder })
        let root = HoverRecorder()
        let first = HoverRecorder()
        let second = HoverRecorder()
        let leaf = NSView()
        first.addSubview(leaf)
        root.addSubview(first)
        root.addSubview(second)

        tracking.update(hitView: leaf, windowNumber: 0, location: .zero)
        tracking.update(hitView: first, windowNumber: 0, location: .zero)
        tracking.update(hitView: second, windowNumber: 0, location: .zero)
        tracking.update(hitView: nil, windowNumber: 0, location: .zero)

        for view in [root, first, second] {
            precondition(view.received == [.mouseEntered, .mouseExited])
        }
    }

    private static func checkMultiClickDrag() {
        let start = NSRange(location: 4, length: 3)
        let left = extendMultiClickSelection(from: start, to: NSRange(location: 0, length: 3), at: 1)
        precondition(left.range == NSRange(location: 0, length: 7) && left.anchor == 7)
        let right = extendMultiClickSelection(from: start, to: NSRange(location: 8, length: 2), at: 9)
        precondition(right.range == NSRange(location: 4, length: 6) && right.anchor == 4)
        let original = extendMultiClickSelection(from: start, to: start, at: 5)
        precondition(original.range == start && original.anchor == 4)
    }
}
