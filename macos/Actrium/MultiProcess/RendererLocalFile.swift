import ActriumIPC
import Foundation
import ImageIO
import UniformTypeIdentifiers

nonisolated final class RendererLocalFile: Sendable {
    enum Failure: LocalizedError {
        case unavailable, changed, invalidOffset, tooManyOpenFiles

        var errorDescription: String? {
            switch self {
            case .unavailable: "The selected file is unavailable."
            case .changed: "The selected file changed. Select it again."
            case .invalidOffset: "Invalid selected file read offset."
            case .tooManyOpenFiles: "Release some selected files before selecting more."
            }
        }
    }

    let reference: GuestFileImportReply.Reference
    private let descriptor: Int32
    private let scopedURL: URL?
    private let modificationSeconds: Int
    private let modificationNanoseconds: Int

    init(url: URL, type: UTType? = nil) throws {
        let scoped = url.startAccessingSecurityScopedResource()
        var opened = false
        defer { if scoped && !opened { url.stopAccessingSecurityScopedResource() } }
        let fd = open(url.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else { throw Failure.unavailable }
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_mode & S_IFMT == S_IFREG,
              (0...9_007_199_254_740_991).contains(info.st_size) else {
            close(fd)
            throw Failure.unavailable
        }
        descriptor = fd
        scopedURL = scoped ? url : nil
        modificationSeconds = info.st_mtimespec.tv_sec
        modificationNanoseconds = info.st_mtimespec.tv_nsec
        let mime = (type ?? UTType(filenameExtension: url.pathExtension))?.preferredMIMEType ?? ""
        reference = .init(fileId: UUID(), name: url.lastPathComponent, size: Int(info.st_size), type: mime)
        opened = true
    }

    deinit {
        close(descriptor)
        scopedURL?.stopAccessingSecurityScopedResource()
    }

    func read(offset: Int, count: Int) throws -> Data {
        guard (0...reference.size).contains(offset), count >= 0 else { throw Failure.invalidOffset }
        try checkUnchanged()
        var data = Data(count: min(count, reference.size - offset))
        let expectedCount = data.count
        if expectedCount > 0 {
            let actualCount = data.withUnsafeMutableBytes { bytes in
                read(into: bytes.baseAddress!, at: off_t(offset), count: expectedCount)
            }
            guard actualCount == expectedCount else { throw Failure.changed }
        }
        try checkUnchanged()
        return data
    }

    func image(thumbnail: Bool) throws -> Data? {
        guard reference.size <= 32 * 1024 * 1024 else { return nil }
        try checkUnchanged()
        var callbacks = CGDataProviderDirectCallbacks(
            version: 0, getBytePointer: nil, releaseBytePointer: nil,
            getBytesAtPosition: { info, buffer, position, count in
                guard let info else { return 0 }
                return Unmanaged<RendererLocalFile>.fromOpaque(info).takeUnretainedValue()
                    .read(into: buffer, at: position, count: count)
            }, releaseInfo: { info in
                if let info { Unmanaged<RendererLocalFile>.fromOpaque(info).release() }
            }
        )
        let info = Unmanaged.passRetained(self)
        guard let provider = CGDataProvider(directInfo: info.toOpaque(), size: off_t(reference.size), callbacks: &callbacks) else {
            info.release()
            throw Failure.unavailable
        }
        let result = RendererAttachmentThumbnail.image(from: provider, thumbnail: thumbnail)
        try checkUnchanged()
        return result
    }

    private func checkUnchanged() throws {
        var info = stat()
        guard fstat(descriptor, &info) == 0 else { throw Failure.unavailable }
        guard info.st_size == reference.size, info.st_mtimespec.tv_sec == modificationSeconds,
              info.st_mtimespec.tv_nsec == modificationNanoseconds else { throw Failure.changed }
    }

    private func read(into buffer: UnsafeMutableRawPointer, at offset: off_t, count: Int) -> Int {
        var total = 0
        while total < count {
            let received = pread(descriptor, buffer + total, count - total, offset + off_t(total))
            if received < 0 && errno == EINTR { continue }
            guard received > 0 else { break }
            total += received
        }
        return total
    }
}

nonisolated struct RendererUploadFile: Sendable {
    let file: RendererLocalFile
    let lease: RendererFileIO.Lease

    var reference: GuestFileImportReply.Reference { file.reference }

    func read(offset: Int, count: Int) async throws -> Data {
        try await lease.perform { try file.read(offset: offset, count: count) }
    }
}
