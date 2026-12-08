import ActriumIPC
import AppKit
import Foundation
import Testing
@testable import Actrium

@MainActor
struct RendererFileImportLifecycleTests {
    @Test func referencesCarryMetadataOnlyAndExpireOnReload() async throws {
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let sizes = [8, 4, 4, 16].map { $0 * 1024 * 1024 }
        let originals = try sizes.enumerated().map { index, size in
            let url = directory.appendingPathComponent("attachment-\(index).pdf")
            try Data([0x42]).write(to: url)
            let handle = try FileHandle(forWritingTo: url)
            try handle.truncate(atOffset: UInt64(size))
            try handle.close()
            return try RendererLocalFile(url: url)
        }
        let picker = ControlledPicker(result: .success(originals.map(SelectedGuestFile.reference)))
        let broker = RendererFileImport(makePicker: { picker })
        let tabId = UUID()
        let result = try await request(broker, tabId: tabId, reloadKey: 1, reference: true) { window }
        let references = try #require(result.references)
        #expect(references.map(\.size) == sizes)
        #expect(result.files.isEmpty)
        #expect(try result.encodedJSON().utf8.count < 1024)
        let fileId = try #require(references.first?.fileId)
        let read = GuestFileAccessCall(reloadKey: 1, fileId: fileId, operation: .read, offset: 0)
        let response = await access(broker, read, tabId: tabId)
        let chunk = try #require(response.data)
        #expect(chunk.count == GuestFileAccessCall.chunkBytes)
        #expect(chunk.first == 0x42)
        #expect(throws: RendererLocalFile.Failure.unavailable) { try broker.file(fileId, tabId: UUID(), reloadKey: 1) }
        broker.update(tabId: tabId, reloadKey: 2)
        #expect(throws: RendererLocalFile.Failure.unavailable) { try broker.file(fileId, tabId: tabId, reloadKey: 1) }
    }

    @Test func fileAccessKeepsItsDocumentQuotaWhileAReplyIsWaiting() async throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try Data([1]).write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }
        let original = try RendererLocalFile(url: url)
        let picker = ControlledPicker(result: .success([.reference(original)]))
        let io = RendererFileIO(maxPerTab: 1)
        let broker = RendererFileImport(fileIO: io, makePicker: { picker })
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let tabId = UUID()
        _ = try await request(broker, tabId: tabId, reloadKey: 1, reference: true) { window }

        let first = GuestFileAccessCall(reloadKey: 1, fileId: original.reference.fileId, operation: .read, offset: 0)
        var finishReply: CheckedContinuation<Void, Never>?
        var replyCancelled: Bool?
        defer { finishReply?.resume() }
        broker.startAccess(first, tabId: tabId) { reply, _ in
            #expect(reply.data == Data([1]))
            await withCheckedContinuation { finishReply = $0 }
            replyCancelled = Task.isCancelled
        } immediate: { _ in Issue.record("The first request should be accepted.") }
        let deadline = ContinuousClock.now + .seconds(1)
        while finishReply == nil && .now < deadline { try await Task.sleep(for: .milliseconds(5)) }
        try #require(finishReply != nil)

        let second = GuestFileAccessCall(reloadKey: 1, fileId: original.reference.fileId, operation: .thumbnail)
        let denied = await access(broker, second, tabId: tabId)
        #expect(denied.error == RendererFileIO.Failure.busy.errorDescription)
        #expect(denied.data == nil)
        _ = try io.reserve(tabId: UUID())

        broker.cancelAccess(.init(id: first.id, reloadKey: 1), tabId: tabId)
        let continuation = finishReply
        finishReply = nil
        continuation?.resume()
        let cancelDeadline = ContinuousClock.now + .seconds(1)
        while replyCancelled == nil && .now < cancelDeadline { try await Task.sleep(for: .milliseconds(5)) }
        #expect(replyCancelled == true)
    }

    @Test func readsAndDecodesAnUnlinkedProviderFileThroughItsDescriptor() throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("\(UUID().uuidString).png")
        let png = try #require(Data(base64Encoded:
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg=="
        ))
        try png.write(to: url)
        let file = try RendererLocalFile(url: url)
        try FileManager.default.removeItem(at: url)
        #expect(try file.read(offset: 0, count: file.reference.size) == png)
        #expect(try file.image(thumbnail: true) != nil)
        #expect(try file.image(thumbnail: false) != nil)
    }

    @Test func rejectsAnOriginalEditedAfterSelection() throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try Data([1]).write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }
        let file = try RendererLocalFile(url: url)
        let handle = try FileHandle(forWritingTo: url)
        try handle.truncate(atOffset: 8)
        try handle.close()
        #expect(throws: RendererLocalFile.Failure.changed) { try file.read(offset: 0, count: 1) }
    }

    @Test func reloadCancelsTheOldRequestAndIgnoresItsLateResult() async throws {
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let oldPicker = ControlledPicker()
        let newPicker = ControlledPicker()
        var pickers = [oldPicker, newPicker]
        let broker = RendererFileImport(makePicker: { pickers.removeFirst() })
        let tabId = UUID()
        defer {
            broker.cancel(tabId: tabId)
            oldPicker.finish(.success([]))
            newPicker.finish(.success([]))
        }
        let oldRequest = Task { try await request(broker, tabId: tabId, reloadKey: 1) { window } }
        try await oldPicker.waitUntilStarted()
        broker.update(tabId: tabId, reloadKey: 2)
        #expect(try await oldRequest.value.error != nil)
        #expect(oldPicker.cancelled)

        let newRequest = Task { try await request(broker, tabId: tabId, reloadKey: 2) { window } }
        try await newPicker.waitUntilStarted()
        oldPicker.finish(.success([.inline(.init(name: "stale.txt", data: Data([1])))]))
        await Task.yield()
        let busy = try await request(broker, tabId: tabId, reloadKey: 2) { window }
        #expect(busy.error == "A selection dialog is already open.")
        newPicker.finish(.success([.inline(.init(name: "current.txt", data: Data([2])))]))
        let result = try await newRequest.value
        #expect(result.error == nil)
        #expect(result.files.map(\.name) == ["current.txt"])
    }

    @Test func aTimedOutRequestReleasesItsPickerAndAllowsRetry() async throws {
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let stalled = ControlledPicker()
        let retry = ControlledPicker(result: .success([.inline(.init(name: "retry.txt", data: Data()))]))
        var pickers = [stalled, retry]
        let broker = RendererFileImport(timeout: 0.1, makePicker: { pickers.removeFirst() })
        let tabId = UUID()
        defer { stalled.finish(.success([])) }
        let pending = Task { try await request(broker, tabId: tabId, reloadKey: 1) { window } }
        try await stalled.waitUntilStarted()
        let result = try await pending.value
        #expect(result.error == "The file selection timed out.")
        #expect(result.files.isEmpty)
        #expect(stalled.cancelled)
        let selected = try await request(broker, tabId: tabId, reloadKey: 1) { window }
        #expect(selected.error == nil)
        #expect(selected.files.map(\.name) == ["retry.txt"])
    }

    @Test func closingTheTabReleasesItsRequestWithoutWaitingForTheProvider() async throws {
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let picker = ControlledPicker()
        let broker = RendererFileImport(makePicker: { picker })
        let tabId = UUID()
        defer { picker.finish(.success([])) }
        let pending = Task { try await request(broker, tabId: tabId, reloadKey: 1) { window } }
        try await picker.waitUntilStarted()
        broker.update(tabId: tabId, reloadKey: 1)
        #expect(!picker.cancelled)
        broker.cancel(tabId: tabId)
        let result = try await pending.value
        #expect(picker.cancelled)
        #expect(result.error != nil)
        #expect(result.files.isEmpty)
    }

    @Test func revokingAuthorizationCancelsAnInFlightSelection() async throws {
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let picker = ControlledPicker()
        let broker = RendererFileImport(makePicker: { picker })
        let tabId = UUID()
        var authorized = true
        defer { picker.finish(.success([])) }
        let pending = Task {
            try await request(broker, tabId: tabId, reloadKey: 1) { authorized ? window : nil }
        }
        try await picker.waitUntilStarted()
        authorized = false
        broker.update(tabId: tabId, reloadKey: 1)
        let result = try await pending.value
        #expect(picker.cancelled)
        #expect(result.error != nil)
        #expect(result.files.isEmpty)
    }

    @Test func lateRevocationPreventsDeliveryOfAlreadyReadFiles() async throws {
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let picker = ControlledPicker()
        let broker = RendererFileImport(makePicker: { picker })
        let tabId = UUID()
        var authorized = true
        let pending = Task {
            try await request(broker, tabId: tabId, reloadKey: 1) { authorized ? window : nil }
        }
        try await picker.waitUntilStarted()
        authorized = false
        picker.finish(.success([.inline(.init(name: "private.txt", data: Data([1])))]))
        let result = try await pending.value
        #expect(result.error == "File import authorization changed.")
        #expect(result.files.isEmpty)
    }

    @Test func cancellationAndReadFailuresAllowTheNextSelection() async throws {
        let window = PickerTestWindow(contentRect: .zero, styleMask: [], backing: .buffered, defer: true)
        let cancelled = ControlledPicker(result: .success([]))
        let failed = ControlledPicker(result: .failure(CocoaError(.fileReadNoSuchFile)))
        let selected = ControlledPicker(result: .success([.inline(.init(name: "retry.txt", data: Data()))]))
        var pickers = [cancelled, failed, selected]
        let broker = RendererFileImport(makePicker: { pickers.removeFirst() })
        let tabId = UUID()
        let first = try await request(broker, tabId: tabId, reloadKey: 1) { window }
        #expect(first.error == nil && first.files.isEmpty)
        let second = try await request(broker, tabId: tabId, reloadKey: 1) { window }
        #expect(second.error == "Could not read the selected items.")
        let third = try await request(broker, tabId: tabId, reloadKey: 1) { window }
        #expect(third.error == nil)
        #expect(third.files.map(\.name) == ["retry.txt"])
    }

    private func request(
        _ broker: RendererFileImport, tabId: UUID, reloadKey: Int, reference: Bool? = nil,
        authorizedWindow: @escaping () -> NSWindow?
    ) async throws -> GuestFileImportReply {
        let call = GuestFileImportCall(reloadKey: reloadKey, source: .photos, accept: [], multiple: true, reference: reference)
        let json = String(decoding: try JSONEncoder().encode(call), as: UTF8.self)
        let response = try await broker.reply(to: json, tabId: tabId) { _ in authorizedWindow() }
        let encoded = try #require(response)
        return try JSONDecoder().decode(GuestFileImportReply.self, from: Data(encoded.utf8))
    }

    private func access(_ broker: RendererFileImport, _ call: GuestFileAccessCall, tabId: UUID) async -> GuestFileAccessReply {
        await withCheckedContinuation { continuation in
            broker.startAccess(call, tabId: tabId) { reply, _ in continuation.resume(returning: reply) }
                immediate: { continuation.resume(returning: $0) }
        }
    }
}

@MainActor
private final class PickerTestWindow: NSWindow {
    override var isKeyWindow: Bool { true }
}

@MainActor
private final class ControlledPicker: FileImportPicking {
    private var continuation: CheckedContinuation<[SelectedGuestFile], Error>?
    private let result: Result<[SelectedGuestFile], Error>?
    private var started = false
    private(set) var cancelled = false

    init(result: Result<[SelectedGuestFile], Error>? = nil) {
        self.result = result
    }

    func pick(_ call: GuestFileImportCall, in window: NSWindow) async throws -> [SelectedGuestFile] {
        started = true
        if let result { return try result.get() }
        return try await withCheckedThrowingContinuation { continuation = $0 }
    }

    // Keep the continuation alive to simulate a provider that calls back after cancellation.
    func cancel() { cancelled = true }

    func finish(_ result: Result<[SelectedGuestFile], Error>) {
        let pending = continuation
        continuation = nil
        pending?.resume(with: result)
    }

    func waitUntilStarted() async throws {
        let deadline = ContinuousClock.now + .seconds(1)
        while !started && ContinuousClock.now < deadline {
            await Task.yield()
        }
        try #require(started)
    }
}
