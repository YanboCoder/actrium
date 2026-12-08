import Foundation

public struct GuestFileImportCall: Codable, Sendable {
    public static let capability = "host:file-import.pick"
    public static let requestEvent = "com.actrium.fileImport.request"
    public static let responseEvent = "com.actrium.fileImport.response"
    public static let timeoutSeconds = 300
    public static let maxRequestBytes = 32 * 1024

    // Leave room for Base64, JSON and protobuf framing in the 10,000,000-byte IPC limit.
    public static let maxBytes = 7 * 1024 * 1024
    public static let maxThumbnailBytes = 12 * 1024

    public enum Source: String, Codable, Sendable {
        case files
        case photos
    }

    public let id: UUID
    public let reloadKey: Int
    public let source: Source
    public let accept: [String]
    public let multiple: Bool
    public let reference: Bool?

    public init(reloadKey: Int, source: Source, accept: [String], multiple: Bool, reference: Bool? = nil) {
        id = UUID()
        self.reloadKey = reloadKey
        self.source = source
        self.accept = accept
        self.multiple = multiple
        self.reference = reference
    }

    public var hasValidArguments: Bool {
        reloadKey >= 0 && (source == .files || accept.isEmpty)
            && accept.count <= 32 && accept.allSatisfy { (1...128).contains($0.utf8.count) }
    }
}

public struct GuestFileImportReply: Codable, Sendable {
    public struct Reference: Codable, Sendable {
        public let fileId: UUID
        public let name: String
        public let size: Int
        public let type: String

        public init(fileId: UUID, name: String, size: Int, type: String) {
            self.fileId = fileId
            self.name = name
            self.size = size
            self.type = type
        }
    }

    public struct File: Codable, Sendable {
        public let name: String
        public let data: Data
        public let thumbnail: Data?
        public let canPreview: Bool?

        public init(name: String, data: Data, thumbnail: Data? = nil, canPreview: Bool? = nil) {
            self.name = name
            self.data = data
            self.thumbnail = thumbnail
            self.canPreview = canPreview
        }
    }

    public let id: UUID
    public let files: [File]
    public let references: [Reference]?
    public let error: String?

    public init(id: UUID, files: [File] = [], references: [Reference]? = nil, error: String? = nil) {
        self.id = id
        self.files = files
        self.references = references
        self.error = error
    }

    public func encodedJSON() throws -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        return String(decoding: try encoder.encode(self), as: UTF8.self)
    }
}

public struct GuestFileAccessCall: Codable, Sendable {
    public static let requestEvent = "com.actrium.fileAccess.request"
    public static let responseEvent = "com.actrium.fileAccess.response"
    public static let timeoutSeconds = 30
    public static let chunkBytes = 256 * 1024
    public static let previewBytes = 2 * 1024 * 1024

    public enum Operation: String, Codable, Sendable { case read, image, thumbnail, release }

    public struct Cancellation: Codable, Sendable {
        public static let event = "com.actrium.fileAccess.cancel"
        public let id: UUID
        public let reloadKey: Int

        public init(id: UUID, reloadKey: Int) {
            self.id = id
            self.reloadKey = reloadKey
        }
    }

    public let id: UUID
    public let reloadKey: Int
    public let fileId: UUID
    public let operation: Operation
    public let offset: Int?

    public init(reloadKey: Int, fileId: UUID, operation: Operation, offset: Int? = nil) {
        id = UUID()
        self.reloadKey = reloadKey
        self.fileId = fileId
        self.operation = operation
        self.offset = offset
    }
}

public struct GuestFileAccessReply: Codable, Sendable {
    public let id: UUID
    public let data: Data?
    public let error: String?

    public init(id: UUID, data: Data? = nil, error: String? = nil) {
        self.id = id
        self.data = data
        self.error = error
    }

    public func encodedJSON() throws -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.withoutEscapingSlashes]
        return String(decoding: try encoder.encode(self), as: UTF8.self)
    }
}
