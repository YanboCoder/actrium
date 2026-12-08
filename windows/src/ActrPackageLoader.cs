using System.IO.Compression;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
#if ACTRIUM_CORE_BINDINGS
using uniffi.actrium_core;
using Core = uniffi.actrium_core.ActriumCoreMethods;
#endif

namespace Actrium.Windows;

internal sealed record VerifiedActrLaunch(
    string ActorType, string Title, string Entry, string Fingerprint,
    string SignerKeyId, string Digest, string ArchivePath, string ContentRoot,
    IReadOnlyList<string> RequiredCapabilities, string? CapabilityManifest, string GuestScript,
    string? CapabilityManifestJson, string SigningPublicKey) : IDisposable
{
    public IReadOnlyList<string> OptionalCapabilities { get; init; } = Array.Empty<string>();

    public bool Declares(string capability) =>
        RequiredCapabilities.Contains(capability, StringComparer.Ordinal)
        || OptionalCapabilities.Contains(capability, StringComparer.Ordinal);

    public void Dispose()
    {
        if (Directory.Exists(ContentRoot))
            Directory.Delete(ContentRoot, recursive: true);
    }
}

internal sealed class ActrPackageLoader
{
    private readonly string dataRoot;
    private readonly string packageDataRoot;

    public ActrPackageLoader(string dataRoot, string? packageDataRoot = null)
    {
        this.dataRoot = Path.GetFullPath(dataRoot);
        this.packageDataRoot = Path.GetFullPath(packageDataRoot ?? dataRoot);
    }

    public Task<VerifiedActrLaunch> OpenLocalAsync(string source, CancellationToken cancellation = default)
    {
#if ACTRIUM_CORE_BINDINGS
        return OpenSignedPackageAsync(source, cancellation);
#else
        return Task.FromException<VerifiedActrLaunch>(
            new PlatformNotSupportedException("This build does not include the ACTR package bindings."));
#endif
    }

#if ACTRIUM_CORE_BINDINGS
    internal const int MaximumArchiveBytes = 128 * 1024 * 1024;
    private static readonly UTF8Encoding GuestEncoding = new(encoderShouldEmitUTF8Identifier: false, throwOnInvalidBytes: true);

    private async Task<VerifiedActrLaunch> OpenSignedPackageAsync(string source, CancellationToken cancellation)
    {
        if (!string.Equals(Path.GetExtension(source), ".actr", StringComparison.OrdinalIgnoreCase))
            throw new InvalidDataException("Select an .actr package.");

        var bytes = await ReadArchiveAsync(source, cancellation).ConfigureAwait(false);
        return await Task.Run(() => VerifyAndStage(bytes, cancellation), cancellation).ConfigureAwait(false);
    }

    internal static async Task<byte[]> ReadArchiveAsync(string path, CancellationToken cancellation, bool requireLocalFile = false)
    {
        await using var stream = new FileStream(path, FileMode.Open, FileAccess.Read,
            FileShare.Read | FileShare.Delete, bufferSize: 4096, FileOptions.Asynchronous | FileOptions.SequentialScan);
        if (requireLocalFile)
            CheckLocalFile(stream, path);
        var size = stream.Length;
        if (size <= 0)
            throw new InvalidDataException("The ACTR archive is empty.");
        if (size > MaximumArchiveBytes)
            throw new ActrOpenException(ActrOpenFailure.PackageTooLarge, "The ACTR archive exceeds the Windows Guest size limit.");
        var bytes = new byte[(int)size];
        await stream.ReadExactlyAsync(bytes, cancellation).ConfigureAwait(false);
        return bytes;
    }

    private static void CheckLocalFile(FileStream stream, string path)
    {
        var fullPath = Path.GetFullPath(path);
        var volume = Path.GetPathRoot(fullPath)!;
        if (!string.Equals(Path.GetExtension(fullPath), ".actr", StringComparison.OrdinalIgnoreCase)
            || volume.StartsWith("\\\\", StringComparison.Ordinal) || new DriveInfo(volume).DriveType == DriveType.Network)
            throw new InvalidDataException("Choose an .actr file on a local volume.");

        var actual = new StringBuilder(32768);
        var length = GetFinalPathNameByHandle(stream.SafeFileHandle, actual, (uint)actual.Capacity, 0);
        if (length == 0)
            throw new IOException("The local Front file path could not be verified.", new Win32Exception(Marshal.GetLastWin32Error()));
        if (length >= actual.Capacity || !string.Equals(actual.ToString(), "\\\\?\\" + fullPath, StringComparison.OrdinalIgnoreCase))
            throw new InvalidDataException("Choose the local Front file directly, without file system links.");
    }

    [DllImport("kernel32", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetFinalPathNameByHandle(
        Microsoft.Win32.SafeHandles.SafeFileHandle file, StringBuilder path, uint capacity, uint flags);

    private VerifiedActrLaunch VerifyAndStage(byte[] archive, CancellationToken cancellation)
    {
        ActrPackageVerificationException.InvalidPackage? verificationError = null;
        foreach (var key in LoadTrustedKeys())
        {
            cancellation.ThrowIfCancellationRequested();
            VerifiedActrPackageInfo verified;
            try
            {
                verified = Core.VerifyActrPackage(archive, key);
            }
            catch (ActrPackageVerificationException.InvalidPackage error)
            {
                verificationError = error;
                continue;
            }
            catch (ActrPackageVerificationException.InvalidPublicKey error)
            {
                throw new ActrOpenException(ActrOpenFailure.PublisherUnverified, "trusted-keys.json contains an invalid Ed25519 public key.", error);
            }
            return PrepareLaunch(archive, verified, key, cancellation);
        }
        throw new InvalidDataException($"The ACTR package did not pass verification. {verificationError?.Message}", verificationError);
    }

    private byte[][] LoadTrustedKeys()
    {
        var path = Path.Combine(dataRoot, "trusted-keys.json");
        if (!File.Exists(path))
            throw new ActrOpenException(ActrOpenFailure.PublisherUnverified, "No trusted ACTR signing key was configured.");

        using var stream = File.OpenRead(path);
        try
        {
            using var document = JsonDocument.Parse(stream);
            var keys = document.RootElement.EnumerateArray().Select(entry => entry.GetProperty("public_key").GetBytesFromBase64()).ToArray();
            if (keys.Length == 0 || keys.Any(key => key.Length != 32))
                throw new ActrOpenException(ActrOpenFailure.PublisherUnverified, "trusted-keys.json must contain raw 32-byte Ed25519 public keys.");
            return keys;
        }
        catch (Exception error) when (error is JsonException or FormatException or InvalidOperationException or KeyNotFoundException)
        {
            throw new ActrOpenException(ActrOpenFailure.PublisherUnverified, "trusted-keys.json must contain an array of base64 public_key entries.", error);
        }
    }

    internal VerifiedActrLaunch PrepareLaunch(byte[] archive, VerifiedActrPackageInfo verified, byte[] trustedKey,
        CancellationToken cancellation)
    {
        if (verified.workloadProfile != "keel.guest/1" || verified.manifest.appId is not { } actorType)
            throw new ActrOpenException(ActrOpenFailure.HostFeatureMissing, "The .actr package must contain a Keel JavaScript Guest.");

        var guest = GuestEncoding.GetString(verified.workloadBytes);
        var fingerprint = Core.StableContentFingerprint(guest);
        var digest = ArchiveDigest(archive);
        var signerKeyId = "actr-pub-" + Convert.ToHexString(SHA256.HashData(trustedKey)[..8]).ToLowerInvariant();
        var packageRoot = PackageRoot;
        var stage = Path.Combine(packageRoot, "content", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(stage);
        try
        {
            ExtractVerifiedFiles(archive, stage, cancellation);
            cancellation.ThrowIfCancellationRequested();
            var archivePath = StoreArchive(packageRoot, digest, archive);
            cancellation.ThrowIfCancellationRequested();
            return new VerifiedActrLaunch(actorType, verified.manifest.name, verified.manifest.entry, fingerprint,
                signerKeyId, digest, archivePath, stage, Array.AsReadOnly(verified.manifest.permissions),
                verified.manifest.capabilities, guest, ReadPackageText(archive, verified.manifest.capabilities),
                Convert.ToBase64String(trustedKey))
            {
                OptionalCapabilities = Array.AsReadOnly(Core.ActrPackageOptionalCapabilities(
                    ReadPackageText(archive, "manifest.toml")!)),
            };
        }
        catch
        {
            Directory.Delete(stage, recursive: true);
            throw;
        }
    }

    private static string? ReadPackageText(byte[] archive, string? entry)
    {
        if (entry is null)
            return null;
        using var zip = new ZipArchive(new MemoryStream(archive), ZipArchiveMode.Read);
        var manifest = zip.GetEntry(entry) ?? throw new InvalidDataException("The signed ACTR package document is missing.");
        if (manifest.Length > 1024 * 1024)
            throw new InvalidDataException("The signed ACTR package document exceeds the size limit.");
        using var reader = new StreamReader(manifest.Open(), GuestEncoding);
        return reader.ReadToEnd();
    }

    internal string CachedArchivePath(string digest) => Path.Combine(PackageRoot, digest + ".actr");

    internal static string ArchiveDigest(byte[] archive) => Convert.ToHexString(SHA256.HashData(archive)).ToLowerInvariant();

    private string PackageRoot => Path.Combine(packageDataRoot, "actr", "packages");

    private static void ExtractVerifiedFiles(byte[] archive, string stage, CancellationToken cancellation)
    {
        using var zip = new ZipArchive(new MemoryStream(archive), ZipArchiveMode.Read);
        var destinations = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var entry in zip.Entries)
        {
            cancellation.ThrowIfCancellationRequested();
            var destination = ResolveEntryPath(stage, entry.FullName);
            if (!destinations.Add(destination))
                throw new InvalidDataException("Two ACTR archive entries resolve to the same Windows path.");
            Directory.CreateDirectory(Path.GetDirectoryName(destination)!);
            entry.ExtractToFile(destination);
        }
    }

    private static string StoreArchive(string root, string digest, byte[] archive)
    {
        var destination = Path.Combine(root, digest + ".actr");
        var candidate = Path.Combine(root, Guid.NewGuid().ToString("N") + ".tmp");
        try
        {
            using (var stream = new FileStream(candidate, FileMode.CreateNew, FileAccess.Write))
                stream.Write(archive);
            File.Move(candidate, destination, overwrite: true);
            return destination;
        }
        finally
        {
            File.Delete(candidate);
        }
    }
#endif

    internal static string ResolveEntryPath(string root, string relativePath)
    {
        var parts = relativePath.Split('/');
        foreach (var part in parts)
        {
            if (part.Length == 0 || part.EndsWith('.') || part.EndsWith(' ')
                || part.Any(character => character < ' ' || "<>:\"\\|?*".Contains(character))
                || IsDeviceName(part))
                throw new InvalidDataException("ACTR package entry has an invalid Windows path.");
        }

        return Path.Combine(root, Path.Combine(parts));
    }

    private static bool IsDeviceName(string part)
    {
        var stem = part.Split('.', 2)[0].TrimEnd(' ').ToUpperInvariant();
        return stem is "CON" or "PRN" or "AUX" or "NUL" or "CONIN$" or "CONOUT$"
            || stem.Length == 4 && (stem.StartsWith("COM", StringComparison.Ordinal) || stem.StartsWith("LPT", StringComparison.Ordinal))
            && "0123456789¹²³".Contains(stem[3]);
    }
}
