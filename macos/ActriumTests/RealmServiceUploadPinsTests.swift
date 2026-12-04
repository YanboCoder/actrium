import Foundation
import Testing
@testable import Actrium

struct RealmServiceUploadPinsTests {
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
