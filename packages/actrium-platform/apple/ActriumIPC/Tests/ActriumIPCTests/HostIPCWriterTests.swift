import Darwin
import XCTest
@testable import ActriumIPC

@MainActor
final class HostIPCWriterTests: XCTestCase {
    /// A Host-to-Renderer viewport that is accepted into the backlog and then
    /// times out before its first byte must surface the outcome and leave the
    /// connection usable, so the caller can re-send the newest size once the
    /// Renderer reader resumes.
    func testAcceptedViewportTimesOutUnwrittenAndRetriesAfterTheReaderResumes() async throws {
        var descriptors: [Int32] = [-1, -1]
        guard Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &descriptors) == 0 else {
            throw IPCError.socketCreationFailed(errno)
        }
        defer { Darwin.close(descriptors[1]) }
        var bytes: Int32 = 4096
        guard setsockopt(descriptors[0], SOL_SOCKET, SO_SNDBUF, &bytes, socklen_t(MemoryLayout.size(ofValue: bytes))) == 0 else {
            throw IPCError.socketCreationFailed(errno)
        }
        let flags = fcntl(descriptors[0], F_GETFL)
        guard flags >= 0, fcntl(descriptors[0], F_SETFL, flags | O_NONBLOCK) >= 0 else {
            throw IPCError.socketCreationFailed(errno)
        }
        let socket = IPCSocket(descriptors[0], writeTimeout: .milliseconds(200))
        defer { socket.stop() }

        // Paused reader: fill the kernel buffer completely, so the next frame
        // cannot write even its header.
        let filler = [UInt8](repeating: 0xAB, count: 4096)
        var fillerBytes = 0
        fill: while true {
            let written = filler.withUnsafeBytes { Darwin.write(descriptors[0], $0.baseAddress!, filler.count) }
            if written > 0 { fillerBytes += written; continue }
            if written < 0, errno == EINTR { continue }
            guard written < 0, errno == EAGAIN || errno == EWOULDBLOCK else {
                throw IPCError.writeFailed(errno)
            }
            break fill
        }

        var viewport = Actrium_Ipc_IPCMessage()
        viewport.updateViewport = Actrium_Ipc_UpdateViewportRequest()
        viewport.updateViewport.tabID = "one"
        viewport.updateViewport.width = 640
        viewport.updateViewport.height = 480
        let payload = try viewport.serializedData()
        let writer = DispatchQueue(label: "test.viewport-writer")

        let timedOut = expectation(description: "The accepted frame reports writeTimedOut")
        try socket.enqueueSend(
            bytes: payload.count + MemoryLayout<UInt32>.size,
            policy: .hostUpdate(.viewport("one")),
            on: writer,
            prepare: { payload },
            completion: { error in
                guard let error, case IPCError.writeTimedOut = error else {
                    return XCTFail("Expected writeTimedOut, got \(String(describing: error))")
                }
                timedOut.fulfill()
            }
        )
        await fulfillment(of: [timedOut], timeout: 3)
        XCTAssertFalse(socket.isStopped, "A pre-write timeout on a host update must not retire the connection")

        // Resume the reader: drain the filler so the socket is writable again.
        var drained = 0
        var buffer = [UInt8](repeating: 0, count: 65536)
        while drained < fillerBytes {
            let count = Darwin.read(descriptors[1], &buffer, buffer.count)
            guard count > 0 else { throw IPCError.connectionClosed }
            drained += count
        }

        // Re-sending the newest size now succeeds and arrives intact.
        let delivered = expectation(description: "The retried frame is written")
        try socket.enqueueSend(
            bytes: payload.count + MemoryLayout<UInt32>.size,
            policy: .hostUpdate(.viewport("one")),
            on: writer,
            prepare: { payload },
            completion: { error in
                XCTAssertNil(error)
                delivered.fulfill()
            }
        )
        await fulfillment(of: [delivered], timeout: 3)

        var frame = [UInt8](repeating: 0, count: payload.count + MemoryLayout<UInt32>.size)
        var received = 0
        while received < frame.count {
            let count = Darwin.read(descriptors[1], &frame[received], frame.count - received)
            guard count > 0 else { throw IPCError.connectionClosed }
            received += count
        }
        let header = frame.withUnsafeBytes { $0.load(as: UInt32.self) }
        XCTAssertEqual(UInt32(bigEndian: header), UInt32(payload.count))
        XCTAssertEqual(Array(frame.dropFirst(MemoryLayout<UInt32>.size)), Array(payload))
    }

    func testStreamCongestionLeavesRoomForAnotherTabsLoadAndRPCReply() async throws {
        let (host, renderer) = try connectedPair()
        let gate = DispatchSemaphore(value: 0)
        defer { gate.signal(); renderer.disconnect(); host.stop() }
        try await blockWriter(host, gate: gate)
        for _ in 1..<IPCFrameLimits.maxQueuedNonRequiredFrames {
            try host.enqueueHostStreamEvent(name: "stream", tabId: "one", retainedBytes: 2) { "{}" }
        }
        XCTAssertThrowsError(try host.enqueueHostStreamEvent(name: "stream", tabId: "one", retainedBytes: 2) { "{}" })

        let reply = expectation(description: "Second tab receives its RPC response")
        let terminal = expectation(description: "First tab receives its terminal event")
        var sawLoad = false
        renderer.onHostEvent = { name, _, tab in
            if name == "stream" { XCTAssertTrue(sawLoad, "The tab load must pass queued stream frames") }
            if name == RealmServiceCall.responseEvent, tab == "two" { reply.fulfill() }
            if name == "terminal", tab == "one" { terminal.fulfill() }
        }
        renderer.onLoadContent = { request, reply in
            XCTAssertEqual(request.tabID, "two")
            sawLoad = true
            reply(true, nil)
        }
        let loadStarted = expectation(description: "Second tab attempts to enqueue its load while the writer is blocked")
        let load = Task {
            loadStarted.fulfill()
            return try await host.loadContent(type: "html", content: "hello", backgroundColor: "", tabId: "two")
        }
        await fulfillment(of: [loadStarted], timeout: 2)
        try host.sendHostEvent(name: RealmServiceCall.responseEvent, userInfoJSON: "{}", tabId: "two")
        try host.enqueueHostStreamEvent(name: "terminal", tabId: "one", retainedBytes: 2, terminal: true) { "{}" }
        gate.signal()
        let loaded = try await load.value
        XCTAssertTrue(loaded)
        await fulfillment(of: [reply, terminal], timeout: 5)
    }

    func testCoalescesPointerAndViewportUpdatesWithoutReorderingAClick() async throws {
        let (host, renderer) = try connectedPair()
        let gate = DispatchSemaphore(value: 0)
        defer { gate.signal(); renderer.disconnect(); host.stop() }
        try await blockWriter(host, gate: gate)
        let drained = expectation(description: "Renderer remains connected and drains the queue")
        var input: [Actrium_Ipc_InputEvent.EventType] = []
        var viewports: [UInt32] = []
        renderer.onInputEvent = { input.append($0.type) }
        renderer.onTabUpdateViewport = { _, _, _, requestId, _ in viewports.append(requestId) }
        renderer.onHostEvent = { name, _, _ in if name == "drained" { drained.fulfill() } }

        var event = Actrium_Ipc_InputEvent()
        event.tabID = "one"
        try host.sendInputEvent(event)
        event.type = .mouseDown
        try host.sendInputEvent(event)
        event.type = .mouseMove
        for id in 1...300 {
            try host.sendInputEvent(event)
            try host.updateViewport(tabId: "one", width: Double(id), height: 100, requestId: UInt32(id), isOverviewMode: false)
        }
        try host.sendHostEvent(name: "drained", userInfoJSON: "{}", tabId: "one")
        gate.signal()

        await fulfillment(of: [drained], timeout: 5)
        XCTAssertEqual(input, [.mouseMove, .mouseDown, .mouseMove])
        XCTAssertEqual(viewports, [300])
    }

    func testSaturatedHostCanDropABusyReplyAndStillDeliverAnotherTabsRPC() async throws {
        try await checkSaturatedFileAccessReply(.init(id: UUID(), error: "File operations are busy."))
    }

    func testSaturatedHostCanDropAReleaseAcknowledgmentAndStillDeliverAnotherTabsRPC() async throws {
        try await checkSaturatedFileAccessReply(.init(id: UUID()))
    }

    private func checkSaturatedFileAccessReply(_ response: GuestFileAccessReply) async throws {
        let (host, renderer) = try connectedPair()
        let gate = DispatchSemaphore(value: 0)
        defer { gate.signal(); renderer.disconnect(); host.stop() }
        try await blockWriter(host, gate: gate)

        for _ in 2..<IPCFrameLimits.maxQueuedRendererFrames {
            try host.sendHostEvent(name: "required", userInfoJSON: "{}", tabId: "one")
        }
        try host.sendHostEvent(name: RealmServiceCall.responseEvent, userInfoJSON: "{}", tabId: "two")
        XCTAssertFalse(try host.sendImmediateFileAccessReply(response, tabId: "one"))

        let rpc = expectation(description: "Another tab receives its already queued RPC reply")
        let admitted = expectation(description: "A later file access reply arrives after capacity returns")
        renderer.onHostEvent = { name, json, tab in
            if name == RealmServiceCall.responseEvent, tab == "two" { rpc.fulfill() }
            guard name == GuestFileAccessCall.responseEvent, tab == "one" else { return }
            defer { admitted.fulfill() }
            do {
                let reply = try JSONDecoder().decode(GuestFileAccessReply.self, from: Data(json.utf8))
                XCTAssertEqual(reply.id, response.id)
                XCTAssertEqual(reply.error, response.error)
                XCTAssertEqual(reply.data, response.data)
            } catch {
                XCTFail("Could not decode the file access reply: \(error)")
            }
        }
        gate.signal()
        await fulfillment(of: [rpc], timeout: 5)
        XCTAssertTrue(try host.sendImmediateFileAccessReply(response, tabId: "one"))
        await fulfillment(of: [admitted], timeout: 5)
    }

    func testCancelledQueuedStreamDoesNotWriteAfterTheReaderRecovers() async throws {
        try await checkQueuedStreamStops(cancel: true)
    }

    func testExpiredQueuedStreamDoesNotWriteAfterTheReaderRecovers() async throws {
        try await checkQueuedStreamStops(cancel: false)
    }

    func testDiscoveryStreamKeepsProfileAndRejectsAStaleReply() async throws {
        enum StaleReply: Error { case changed }
        let (host, renderer) = try connectedPair()
        let gate = DispatchSemaphore(value: 0)
        defer { gate.signal(); renderer.disconnect(); host.stop() }
        try await blockWriter(host, gate: gate)

        let event = RealmDiscoveryRequest.responseEvent
        let delivered = expectation(description: "Renderer receives the terminal Discovery failure")
        var replies: [String] = []
        renderer.onHostEvent = { name, json, _ in
            guard name == event else { return }
            replies.append(json)
            if json == "failure" { delivered.fulfill() }
        }
        try host.enqueueHostStreamEvent(name: event, tabId: "discovery", retainedBytes: 7) { "profile" }
        let delivery = Task {
            do {
                try await host.sendHostStreamEvent(name: event, tabId: "discovery", retainedBytes: 5) {
                    throw StaleReply.changed
                }
                XCTFail("A stale reply cannot be written")
            } catch StaleReply.changed {
                try await host.sendHostStreamEvent(name: event, tabId: "discovery", retainedBytes: 7, terminal: true) {
                    "failure"
                }
            }
        }
        gate.signal()
        try await delivery.value
        await fulfillment(of: [delivered], timeout: 3)
        XCTAssertEqual(replies, ["profile", "failure"])
    }

    func testCancelledStreamReclaimsCapacityBeforeTheWriterUnblocks() async throws {
        let (host, renderer) = try connectedPair()
        let gate = DispatchSemaphore(value: 0)
        defer { gate.signal(); renderer.disconnect(); host.stop() }
        try await blockWriter(host, gate: gate)

        let started = expectation(description: "The send starts before filling the rest of the queue")
        let cancelled = expectation(description: "The queued send is cancelled")
        let send = Task {
            started.fulfill()
            do {
                try await host.sendHostStreamEvent(name: "stale", tabId: "one", retainedBytes: 2) { "{}" }
                XCTFail("The queued write should be cancelled")
            } catch is CancellationError {
                cancelled.fulfill()
            } catch {
                XCTFail("Unexpected send error: \(error)")
            }
        }
        await fulfillment(of: [started], timeout: 2)
        for _ in 2..<IPCFrameLimits.maxQueuedNonRequiredFrames {
            try host.enqueueHostStreamEvent(name: "stream", tabId: "one", retainedBytes: 2) { "{}" }
        }
        XCTAssertThrowsError(try host.enqueueHostStreamEvent(name: "new", tabId: "two", retainedBytes: 2) { "{}" })
        send.cancel()
        await fulfillment(of: [cancelled], timeout: 2)
        try host.enqueueHostStreamEvent(name: "new", tabId: "two", retainedBytes: 2) { "{}" }
        await send.value
    }

    private func checkQueuedStreamStops(cancel: Bool) async throws {
        let (host, renderer) = try connectedPair(writeTimeout: cancel ? .seconds(10) : .milliseconds(200))
        let gate = DispatchSemaphore(value: 0)
        defer { gate.signal(); renderer.disconnect(); host.stop() }
        try await blockWriter(host, gate: gate)
        let ended = expectation(description: "Queued stream settles while writer is still blocked")
        let started = expectation(description: "Stream task starts")
        let drained = expectation(description: "Writer passes the cancelled frame and delivers the next stream frame")
        renderer.onHostEvent = { name, _, _ in
            if name == "stale" { XCTFail("A cancelled or expired queued frame was written") }
            if name == "drained" { drained.fulfill() }
        }
        let send = Task {
            started.fulfill()
            defer { ended.fulfill() }
            do {
                try await host.sendHostStreamEvent(name: "stale", tabId: "one", retainedBytes: 2) { "{}" }
                XCTFail("The queued stream must stop")
            } catch is CancellationError {
                XCTAssertTrue(cancel)
            } catch IPCError.writeTimedOut {
                XCTAssertFalse(cancel)
            } catch {
                XCTFail("Unexpected send outcome: \(error)")
            }
        }
        await fulfillment(of: [started], timeout: 2)
        if cancel { send.cancel() }
        await fulfillment(of: [ended], timeout: 2)
        try host.enqueueHostStreamEvent(name: "drained", tabId: "two", retainedBytes: 2) { "{}" }
        gate.signal()
        await fulfillment(of: [drained], timeout: 5)
        await send.value
    }

    private func blockWriter(_ host: IPCConnection, gate: DispatchSemaphore) async throws {
        let entered = expectation(description: "Background writer is occupied")
        try host.enqueueHostStreamEvent(name: "blocker", tabId: "one", retainedBytes: 2) {
            entered.fulfill()
            guard gate.wait(timeout: .now() + 8) == .success else { throw IPCError.writeTimedOut }
            return "{}"
        }
        await fulfillment(of: [entered], timeout: 2)
    }

    private func connectedPair(writeTimeout: DispatchTimeInterval = .seconds(10)) throws
        -> (IPCConnection, IPCHelperConnection) {
        var descriptors: [Int32] = [-1, -1]
        guard Darwin.socketpair(AF_UNIX, SOCK_STREAM, 0, &descriptors) == 0 else {
            throw IPCError.socketCreationFailed(errno)
        }
        let host = IPCConnection(tabId: "tab", connectedSocket: descriptors[0], writeTimeout: writeTimeout)
        let renderer = IPCHelperConnection(tabId: "tab", connectedSocket: descriptors[1])
        try host.start()
        try renderer.connect()
        return (host, renderer)
    }
}
