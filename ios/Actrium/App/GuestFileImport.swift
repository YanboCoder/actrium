import Foundation
import ImageIO
import PhotosUI
import React
import UIKit
import UniformTypeIdentifiers

private let guestFileImportMaxBytes = 7 * 1024 * 1024
private let guestFileImportMaxThumbnailBytes = 12 * 1024
private let guestFileImportMaxCount = 10

private struct GuestImportedFile {
    let name: String
    let data: Data
    let thumbnail: Data?
    let canPreview: Bool
}

private enum GuestFileImportFailure: LocalizedError {
    case invalidArguments
    case unavailable
    case tooManyFiles
    case tooLarge
    case unsupportedFilter
    case unreadableItem
    case cacheFull
    case notAnImage

    var errorDescription: String? {
        switch self {
        case .invalidArguments: "Invalid picker arguments."
        case .unavailable: "This attachment is unavailable in the current document."
        case .tooManyFiles: "Select at most 10 attachments at a time."
        case .tooLarge: "Selected attachments exceed the 7 MiB limit."
        case .unsupportedFilter: "The requested file type filter is invalid."
        case .unreadableItem: "Could not read a selected item."
        case .cacheFull: "The attachment cache is full. Remove an attachment or close an unused tab."
        case .notAnImage: "This attachment has no image preview."
        }
    }
}

@objc(GuestFileImport)
final class GuestFileImportModule: NSObject {
    private struct CachedFile {
        let tabId: String
        let reloadKey: Int
        let name: String
        let data: Data
        let thumbnail: Data?
        let canPreview: Bool
        var previewURL: URL?
    }

    private static var cachedFiles: [UUID: CachedFile] = [:]
    private static var activePicker: GuestFileImportPicker?

    @objc(pick:reloadKey:source:accept:multiple:resolver:rejecter:)
    func pick(
        _ tabId: String, reloadKey: NSNumber, source: String, accept: [String], multiple: Bool,
        resolver resolve: @escaping RCTPromiseResolveBlock, rejecter reject: @escaping RCTPromiseRejectBlock
    ) {
        pickFiles(tabId, reloadKey: reloadKey, source: source, accept: accept, multiple: multiple,
                  cache: false, resolve: resolve, reject: reject)
    }

    @objc(pickCached:reloadKey:source:accept:multiple:resolver:rejecter:)
    func pickCached(
        _ tabId: String, reloadKey: NSNumber, source: String, accept: [String], multiple: Bool,
        resolver resolve: @escaping RCTPromiseResolveBlock, rejecter reject: @escaping RCTPromiseRejectBlock
    ) {
        pickFiles(tabId, reloadKey: reloadKey, source: source, accept: accept, multiple: multiple,
                  cache: true, resolve: resolve, reject: reject)
    }

    private func pickFiles(
        _ tabId: String, reloadKey: NSNumber, source: String, accept: [String], multiple: Bool, cache: Bool,
        resolve: @escaping RCTPromiseResolveBlock, reject: @escaping RCTPromiseRejectBlock
    ) {
        guard !tabId.isEmpty, reloadKey.intValue >= 0,
              let pickerSource = GuestFileImportPicker.Source(rawValue: source),
              accept.count <= 32, accept.allSatisfy({ (1...128).contains($0.utf8.count) }),
              pickerSource == .files || accept.isEmpty else {
            reject("invalid_file_import", GuestFileImportFailure.invalidArguments.localizedDescription, nil)
            return
        }
        let contentTypes: [UTType]
        do {
            contentTypes = try accept.map(Self.contentType)
        } catch {
            reject("invalid_file_import", error.localizedDescription, error as NSError)
            return
        }

        DispatchQueue.main.async {
            guard let window = Self.owningWindow(tabId: tabId, reloadKey: reloadKey.intValue),
                  Self.activePicker == nil,
                  let presenter = Self.presenter(in: window) else {
                reject("file_import_failed", "A selection dialog is already open or the tab is unavailable.", nil)
                return
            }
            let picker = GuestFileImportPicker(
                source: pickerSource, contentTypes: contentTypes, multiple: multiple, presenter: presenter
            ) { result in
                Self.activePicker = nil
                switch result {
                case .failure(let error):
                    reject("file_import_failed", error.localizedDescription, error as NSError)
                case .success(let files):
                    // The picker can finish after a tab was closed or replaced.
                    // Do not let that late result allocate cache for a dead Guest.
                    guard Self.owningWindow(tabId: tabId, reloadKey: reloadKey.intValue) != nil else {
                        reject("file_import_failed", GuestFileImportFailure.unavailable.localizedDescription, nil)
                        return
                    }
                    if cache {
                        do {
                            resolve(["files": try Self.cache(
                                files, tabId: tabId, reloadKey: reloadKey.intValue
                            )])
                        } catch {
                            reject("file_import_failed", error.localizedDescription, error as NSError)
                        }
                    } else {
                        resolve(["files": files.map { file in
                            Self.withThumbnail([
                                "name": file.name,
                                "base64": file.data.base64EncodedString(),
                            ], file.thumbnail)
                        }])
                    }
                }
            }
            Self.activePicker = picker
            picker.present()
        }
    }

    @objc(cachedAttachment:reloadKey:action:fileId:resolver:rejecter:)
    func cachedAttachment(
        _ tabId: String, reloadKey: NSNumber, action: String, fileId: String,
        resolver resolve: @escaping RCTPromiseResolveBlock, rejecter reject: @escaping RCTPromiseRejectBlock
    ) {
        guard let id = UUID(uuidString: fileId) else {
            reject("invalid_cached_attachment", "Invalid attachment request.", nil)
            return
        }
        DispatchQueue.main.async {
            do {
                switch action {
                case "read":
                    let file = try Self.cachedFile(id, tabId: tabId, reloadKey: reloadKey.intValue)
                    resolve(["filename": file.name, "base64": file.data.base64EncodedString()])
                case "preview":
                    let url = try Self.previewURL(id, tabId: tabId, reloadKey: reloadKey.intValue)
                    resolve(url.absoluteString)
                case "release":
                    try Self.release(id, tabId: tabId, reloadKey: reloadKey.intValue)
                    resolve(nil)
                default:
                    reject("invalid_cached_attachment", "Invalid attachment request.", nil)
                }
            } catch {
                reject("cached_attachment_failed", error.localizedDescription, error as NSError)
            }
        }
    }

    @MainActor
    private static func owningWindow(tabId: String, reloadKey: Int) -> UIWindow? {
        guard let id = UUID(uuidString: tabId),
              BrowserViewModel.instance(containingTabId: id, reloadNonce: reloadKey) != nil
        else { return nil }
        return ActriumReactNativeHost.shared.cachedViewForTab(tabId: id)?.window
    }

    @MainActor
    static func discardCachedFiles(forTab tabId: UUID) {
        let key = tabId.uuidString
        let ids = cachedFiles.compactMap { id, file in file.tabId == key ? id : nil }
        ids.forEach(discard)
    }

    @MainActor
    private static func cache(
        _ files: [GuestImportedFile], tabId: String, reloadKey: Int
    ) throws -> [[String: Any]] {
        let stale = cachedFiles.compactMap { id, file in
            file.tabId == tabId && file.reloadKey != reloadKey ? id : nil
        }
        stale.forEach(discard)
        let used = cachedFiles.values.reduce(0) { $0 + $1.data.count }
        let added = files.reduce(0) { $0 + $1.data.count }
        guard files.count <= 64 - cachedFiles.count, added <= 64 * 1024 * 1024 - used else {
            throw GuestFileImportFailure.cacheFull
        }

        return files.map { file in
            let id = UUID()
            cachedFiles[id] = CachedFile(
                tabId: tabId, reloadKey: reloadKey, name: file.name, data: file.data,
                thumbnail: file.thumbnail, canPreview: file.canPreview, previewURL: nil
            )
            return withThumbnail([
                "fileId": id.uuidString,
                "name": file.name,
                "size": file.data.count,
                "canPreview": file.canPreview,
            ], file.thumbnail)
        }
    }

    @MainActor
    private static func cachedFile(_ id: UUID, tabId: String, reloadKey: Int) throws -> CachedFile {
        guard let file = cachedFiles[id], file.tabId == tabId, file.reloadKey == reloadKey else {
            throw GuestFileImportFailure.unavailable
        }
        return file
    }

    @MainActor
    private static func previewURL(_ id: UUID, tabId: String, reloadKey: Int) throws -> URL {
        let file = try cachedFile(id, tabId: tabId, reloadKey: reloadKey)
        guard file.canPreview else { throw GuestFileImportFailure.notAnImage }
        if let url = file.previewURL { return url }

        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("ActriumGuestFileImport", isDirectory: true)
        try FileManager.default.createDirectory(
            at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700]
        )
        let pathExtension = (file.name as NSString).pathExtension
        let safeExtension = pathExtension.range(of: "^[a-zA-Z0-9]{1,12}$", options: .regularExpression) != nil
            ? ".\(pathExtension)" : ""
        let url = directory.appendingPathComponent(id.uuidString + safeExtension)
        try file.data.write(to: url, options: .atomic)
        cachedFiles[id]?.previewURL = url
        return url
    }

    @MainActor
    private static func release(_ id: UUID, tabId: String, reloadKey: Int) throws {
        guard reloadKey >= 0 else { throw GuestFileImportFailure.unavailable }
        if let file = cachedFiles[id] {
            guard file.tabId == tabId, file.reloadKey == reloadKey else {
                throw GuestFileImportFailure.unavailable
            }
            discard(id)
        }
    }

    @MainActor
    private static func discard(_ id: UUID) {
        guard let file = cachedFiles.removeValue(forKey: id) else { return }
        if let url = file.previewURL { try? FileManager.default.removeItem(at: url) }
    }

    private static func withThumbnail(_ item: [String: Any], _ thumbnail: Data?) -> [String: Any] {
        var output = item
        if let thumbnail { output["thumbnailBase64"] = thumbnail.base64EncodedString() }
        return output
    }

    private static func contentType(for filter: String) throws -> UTType {
        switch filter {
        case "*/*": return .data
        case "image/*": return .image
        case "audio/*": return .audio
        case "video/*": return .movie
        default:
            let type = filter.hasPrefix(".")
                ? UTType(filenameExtension: String(filter.dropFirst()))
                : UTType(mimeType: filter)
            guard let type else { throw GuestFileImportFailure.unsupportedFilter }
            return type
        }
    }

    @MainActor
    private static func presenter(in window: UIWindow) -> UIViewController? {
        var controller = window.rootViewController
        while let presented = controller?.presentedViewController {
            controller = presented
        }
        return controller
    }

    @objc static func requiresMainQueueSetup() -> Bool { false }
}

private enum GuestFileImportSource: String {
    case files
    case photos
}

private final class GuestFileImportPicker: NSObject {
    typealias Source = GuestFileImportSource

    private let source: Source
    private let contentTypes: [UTType]
    private let multiple: Bool
    private weak var presenter: UIViewController?
    private var completion: ((Result<[GuestImportedFile], Error>) -> Void)?

    init(
        source: Source, contentTypes: [UTType], multiple: Bool, presenter: UIViewController,
        completion: @escaping (Result<[GuestImportedFile], Error>) -> Void
    ) {
        self.source = source
        self.contentTypes = contentTypes
        self.multiple = multiple
        self.presenter = presenter
        self.completion = completion
    }

    func present() {
        switch source {
        case .files:
            let picker = UIDocumentPickerViewController(
                forOpeningContentTypes: contentTypes.isEmpty ? [.data] : contentTypes, asCopy: true
            )
            picker.allowsMultipleSelection = multiple
            picker.delegate = self
            presenter?.present(picker, animated: true)
        case .photos:
            var configuration = PHPickerConfiguration()
            configuration.filter = .images
            configuration.preferredAssetRepresentationMode = .current
            configuration.selectionLimit = multiple ? guestFileImportMaxCount : 1
            if multiple { configuration.selection = .ordered }
            let picker = PHPickerViewController(configuration: configuration)
            picker.delegate = self
            presenter?.present(picker, animated: true)
        }
    }

    private func finish(_ result: Result<[GuestImportedFile], Error>) {
        let complete = completion
        completion = nil
        DispatchQueue.main.async {
            complete?(result)
        }
    }

    private func read(_ urls: [URL]) {
        guard urls.count <= guestFileImportMaxCount else {
            finish(.failure(GuestFileImportFailure.tooManyFiles))
            return
        }
        DispatchQueue.global(qos: .userInitiated).async {
            do {
                var remaining = guestFileImportMaxBytes
                let files = try urls.map { url -> GuestImportedFile in
                    let file = try Self.readFile(url, limit: remaining)
                    remaining -= file.data.count
                    return file
                }
                self.finish(.success(files))
            } catch {
                self.finish(.failure(error))
            }
        }
    }

    private func readPhotos(_ results: [PHPickerResult]) {
        guard results.count <= guestFileImportMaxCount else {
            finish(.failure(GuestFileImportFailure.tooManyFiles))
            return
        }
        readPhoto(results, at: 0, remaining: guestFileImportMaxBytes, files: [])
    }

    private func readPhoto(
        _ results: [PHPickerResult], at index: Int, remaining: Int, files: [GuestImportedFile]
    ) {
        guard index < results.count else {
            finish(.success(files))
            return
        }
        let provider = results[index].itemProvider
        guard let type = provider.registeredTypeIdentifiers.first(where: {
            UTType($0)?.conforms(to: .image) == true
        }) else {
            finish(.failure(GuestFileImportFailure.unreadableItem))
            return
        }
        provider.loadFileRepresentation(forTypeIdentifier: type) { url, error in
            do {
                if let error { throw error }
                guard let url else { throw GuestFileImportFailure.unreadableItem }
                let file = try Self.readFile(url, limit: remaining)
                self.readPhoto(
                    results, at: index + 1, remaining: remaining - file.data.count, files: files + [file]
                )
            } catch {
                self.finish(.failure(error))
            }
        }
    }

    private static func readFile(_ url: URL, limit: Int) throws -> GuestImportedFile {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        let values = try url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
        guard values.isRegularFile == true, let size = values.fileSize, size <= limit else {
            throw GuestFileImportFailure.tooLarge
        }
        let data = try Data(contentsOf: url)
        guard data.count <= limit else { throw GuestFileImportFailure.tooLarge }
        let image = Self.inspectImage(data: data, fileExtension: url.pathExtension)
        return GuestImportedFile(
            name: url.lastPathComponent, data: data,
            thumbnail: image.thumbnail, canPreview: image.canPreview
        )
    }

    private static func inspectImage(data: Data, fileExtension: String) -> (canPreview: Bool, thumbnail: Data?) {
        guard let source = CGImageSourceCreateWithData(
            data as CFData, [kCGImageSourceShouldCache: false] as CFDictionary
        ) else { return (false, nil) }
        let options: [CFString: Any] = [
            kCGImageSourceThumbnailMaxPixelSize: 128,
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
        ]
        guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else {
            return (true, nil)
        }
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            output, UTType.jpeg.identifier as CFString, 1, nil
        ) else { return (true, nil) }
        CGImageDestinationAddImage(destination, image, [kCGImageDestinationLossyCompressionQuality: 0.7] as CFDictionary)
        guard CGImageDestinationFinalize(destination), output.length <= guestFileImportMaxThumbnailBytes else {
            return (true, nil)
        }
        return (true, output as Data)
    }
}

extension GuestFileImportPicker: UIDocumentPickerDelegate {
    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
        read(urls)
    }

    func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
        finish(.success([]))
    }
}

extension GuestFileImportPicker: PHPickerViewControllerDelegate {
    func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
        picker.dismiss(animated: true)
        readPhotos(results)
    }
}
