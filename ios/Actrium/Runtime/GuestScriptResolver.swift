import Foundation

/// Resolves the guest script for a tab from its extracted package directory,
/// falling back to the inline script text.
///
/// Ported verbatim from the macOS renderer
/// (`ActriumServiceViewController.resolvedGuestScript(fromConfig:)`): the
/// runtime prefers the digest-addressed extraction directory, but falls back
/// to the inline `unifiedScript` when the bytes are unavailable — for example
/// when the temp extraction directory has been cleaned by the system.
enum GuestScriptResolver {
    /// - Parameters:
    ///   - extractedPath: Absolute path of the extracted package root.
    ///   - entry: Manifest entry file name, relative to `extractedPath`.
    ///   - inlineScript: Inline script text used as the fallback.
    /// - Returns: The entry file's contents, or `inlineScript` when the entry
    ///   is missing, escapes the extraction root, unreadable, or empty.
    static func resolvedGuestScript(
        extractedPath: String?,
        entry: String?,
        inlineScript: String?
    ) -> String? {
        guard let extractedPath else {
            return inlineScript
        }
        guard let entry = entry, !entry.isEmpty, !entry.hasPrefix("/") else {
            return inlineScript
        }

        let root = URL(fileURLWithPath: extractedPath, isDirectory: true)
            .resolvingSymlinksInPath().standardizedFileURL
        let candidate = root.appendingPathComponent(entry)
            .resolvingSymlinksInPath().standardizedFileURL
        guard candidate.path.hasPrefix(root.path + "/"),
              let script = try? String(contentsOf: candidate, encoding: .utf8),
              !script.isEmpty else {
            return inlineScript
        }
        return script
    }
}
