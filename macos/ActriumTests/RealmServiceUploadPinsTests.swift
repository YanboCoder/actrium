import ActrBindings
import Foundation
import os
import Testing
@testable import Actrium

struct RealmServiceUploadPinsTests {
    @Test func stalledFileReadDoesNotBlockTheUploadActorOrItsDeadline() async throws {
        let tab = UUID()
        let io = RendererFileIO(maxPerTab: 1)
        let blocked = BlockedUploadRead()
        let actor = UploadActorProbe()
        let upload = Task { try await actor.upload(try io.reserve(tabId: tab), blocked: blocked) }
        defer { blocked.resume.signal() }

        let startDeadline = ContinuousClock.now + .seconds(1)
        while !blocked.started.withLock({ $0 }) && .now < startDeadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        try #require(blocked.started.withLock { $0 })
        #expect(await actor.rpc() == "RPC completed")
        #expect(!blocked.finished.withLock { $0 })

        do {
            try await upload.value
            Issue.record("Expected the upload deadline to expire.")
        } catch ActrBindings.ActrError.TimedOut {
            #expect(!blocked.finished.withLock { $0 })
        }
        #expect(throws: RendererFileIO.Failure.busy) { try io.reserve(tabId: tab) }
    }

    @Test func uploadRemembersThePeerAndOnlyAcceptsOneFile() throws {
        var uploads = RealmServiceUploadPins<String>()
        let scope = RealmServiceUploadScope()
        let id = UUID()
        let route = "example.FileService.Open"
        try uploads.reserve(id, route: route, scope: scope)
        try uploads.pin(id, peer: "actr-A")
        uploads.release(id)

        let first = try uploads.acquire(id, scope: scope, sending: true)
        #expect(first.peer == "actr-A")
        #expect(first.route == route)
        #expect(throws: RealmServiceError.self) { try uploads.acquire(id, scope: scope, sending: false) }
        uploads.release(id)
        #expect(throws: RealmServiceError.self) { try uploads.acquire(id, scope: scope, sending: true) }
        #expect(try uploads.acquire(id, scope: scope, sending: false).peer == "actr-A")

        uploads.close(id, scope: scope)
        #expect(!uploads.isActive(id))
        #expect(throws: RealmServiceError.self) { try uploads.acquire(id, scope: scope, sending: false) }
    }

    @Test func expiredPinsCannotBeUsedOrBlockANewUpload() throws {
        var uploads = RealmServiceUploadPins<String>()
        let scope = RealmServiceUploadScope()
        let id = UUID()
        try uploads.reserve(id, route: "example.FileService.Open", scope: scope, now: .now - .seconds(301))
        uploads.release(id)
        #expect(throws: RealmServiceError.self) { try uploads.acquire(id, scope: scope, sending: true) }
        try uploads.reserve(id, route: "example.FileService.Open", scope: scope)
        try uploads.pin(id, peer: "actr-B")
        uploads.release(id)
        #expect(try uploads.acquire(id, scope: scope, sending: false).peer == "actr-B")
    }

    @Test func hostChunksAWholeFileInOrder() {
        let file = Data((0..<33_000).map { UInt8(truncatingIfNeeded: $0) })
        let chunks = Array(RealmServiceUploadChunks(file: file, chunkSize: 16_384))
        #expect(chunks.map(\.sequence) == [1, 2, 3])
        #expect(chunks.map { $0.payload.count } == [16_384, 16_384, 232])
        #expect(chunks.reduce(into: Data()) { $0.append($1.payload) } == file)
        #expect(Array(RealmServiceUploadChunks(file: Data(), chunkSize: 16_384)).isEmpty)
    }
}

private nonisolated final class BlockedUploadRead: Sendable {
    let started = OSAllocatedUnfairLock(initialState: false)
    let finished = OSAllocatedUnfairLock(initialState: false)
    let resume = DispatchSemaphore(value: 0)

    func read() -> Data {
        started.withLock { $0 = true }
        _ = resume.wait(timeout: .now() + .seconds(4))
        finished.withLock { $0 = true }
        return Data([1])
    }
}

private actor UploadActorProbe {
    func rpc() -> String { "RPC completed" }

    func upload(_ lease: RendererFileIO.Lease, blocked: BlockedUploadRead) async throws {
        try await RealmServiceUploadDeadline.run(for: .seconds(1)) {
            try await self.read(lease, blocked: blocked)
        }
    }

    private func read(_ lease: RendererFileIO.Lease, blocked: BlockedUploadRead) async throws {
        _ = try await lease.perform { blocked.read() }
    }
}

extension RealmServiceUploadPinsTests {
    @Test func retiringRendererUnpinsUploadsAndInvalidatesInFlightWork() throws {
        let previous = RealmServiceUploadScope()
        let replacement = RealmServiceUploadScope()
        let id = UUID()
        var uploads = RealmServiceUploadPins<String>()
        try uploads.reserve(id, route: "example.FileService.Open", scope: previous)
        try uploads.pin(id, peer: "actr-A")
        uploads.release(id)

        #expect(throws: RealmServiceError.self) { try uploads.acquire(id, scope: replacement, sending: true) }
        #expect(try uploads.acquire(id, scope: previous, sending: true).peer == "actr-A")
        previous.invalidate()
        #expect(!uploads.isActive(id))
        #expect(throws: RealmServiceError.self) { try uploads.acquire(id, scope: previous, sending: false) }

        try uploads.reserve(id, route: "example.FileService.Open", scope: replacement)
        try uploads.pin(id, peer: "actr-B")
        uploads.close(id, scope: previous)
        uploads.release(id)
        #expect(try uploads.acquire(id, scope: replacement, sending: false).peer == "actr-B")
    }
}

extension RealmServiceUploadPinsTests {
    @Test func retiringOneServiceConnectionLeavesUnrelatedUploadsOnTheirPeer() throws {
        var uploads = RealmServiceUploadPins<String>()
        let scope = RealmServiceUploadScope()
        let first = UUID()
        let second = UUID()
        for (id, peer) in [(first, "actr-A"), (second, "actr-B")] {
            try uploads.reserve(id, route: "example.FileService.Open", scope: scope)
            try uploads.pin(id, peer: peer)
            uploads.release(id)
        }
        _ = try uploads.acquire(first, scope: scope, sending: true)

        uploads.invalidate { $0 == "actr-A" }

        #expect(!uploads.isActive(first))
        #expect(throws: RealmServiceError.self) { try uploads.acquire(first, scope: scope, sending: false) }
        #expect(try uploads.acquire(second, scope: scope, sending: true).peer == "actr-B")
    }

    @Test func closingAnOpeningUploadPreventsTheLateOpenFromReestablishingThePin() throws {
        var uploads = RealmServiceUploadPins<String>()
        let scope = RealmServiceUploadScope()
        let id = UUID()
        try uploads.reserve(id, route: "example.FileService.Open", scope: scope)

        uploads.close(id, scope: scope)

        #expect(throws: RealmServiceError.self) { try uploads.pin(id, peer: "actr-A") }
        uploads.release(id)
        #expect(!uploads.isActive(id))
    }
}
