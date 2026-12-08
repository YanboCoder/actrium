import ActriumIPC
import Foundation
import ImageIO
import UniformTypeIdentifiers

nonisolated enum RendererAttachmentThumbnail {
    private static let rasterExtensions: Set<String> = [
        "png", "jpg", "jpeg", "jpe", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif", "avif",
    ]
    private static let rasterTypes: Set<String> = [
        UTType.png.identifier, UTType.jpeg.identifier, UTType.gif.identifier, UTType.bmp.identifier,
        UTType.tiff.identifier, "org.webmproject.webp", "public.heic", "public.heif", "public.avif",
    ]

    static func inspect(data: Data, fileExtension: String) -> (canPreview: Bool, thumbnail: Data?) {
        guard let source = CGImageSourceCreateWithData(data as CFData, [kCGImageSourceShouldCache: false] as CFDictionary),
              let type = CGImageSourceGetType(source) as String?,
              rasterTypes.contains(type),
              let metadata = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = metadata[kCGImagePropertyPixelWidth] as? Int, (1...8192).contains(width),
              let height = metadata[kCGImagePropertyPixelHeight] as? Int, (1...8192).contains(height) else {
            return (false, nil)
        }
        guard rasterExtensions.contains(fileExtension.lowercased()) else { return (true, nil) }
        let options: [CFString: Any] = [
            kCGImageSourceThumbnailMaxPixelSize: 128,
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
        ]
        guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else {
            return (true, nil)
        }
        return (true, encode(image, quality: 0.7) ?? encode(image, quality: 0.42))
    }

    static func image(from provider: CGDataProvider, thumbnail: Bool) -> Data? {
        guard let source = CGImageSourceCreateWithDataProvider(provider, [kCGImageSourceShouldCache: false] as CFDictionary),
              let type = CGImageSourceGetType(source) as String?, rasterTypes.contains(type),
              let metadata = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = metadata[kCGImagePropertyPixelWidth] as? Int, (1...8192).contains(width),
              let height = metadata[kCGImagePropertyPixelHeight] as? Int, (1...8192).contains(height) else { return nil }
        let limit = thumbnail ? GuestFileImportCall.maxThumbnailBytes : GuestFileAccessCall.previewBytes
        for pixels in thumbnail ? [128] : [2048, 1024, 512] {
            let options: [CFString: Any] = [
                kCGImageSourceThumbnailMaxPixelSize: pixels,
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
            ]
            guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else { return nil }
            let hasAlpha = [.first, .last, .premultipliedFirst, .premultipliedLast].contains(image.alphaInfo)
            let rendered = !thumbnail && hasAlpha
                ? encode(image, type: .png, limit: limit)
                : encode(image, quality: 0.85, limit: limit) ?? encode(image, quality: 0.42, limit: limit)
            if let bytes = rendered {
                return bytes
            }
        }
        return nil
    }

    private static func encode(
        _ image: CGImage, type: UTType = .jpeg, quality: Double? = nil, limit: Int = GuestFileImportCall.maxThumbnailBytes
    ) -> Data? {
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil) else { return nil }
        let options = quality.map { [kCGImageDestinationLossyCompressionQuality: $0] as CFDictionary }
        CGImageDestinationAddImage(destination, image, options)
        guard CGImageDestinationFinalize(destination), output.length <= limit else { return nil }
        return output as Data
    }
}
