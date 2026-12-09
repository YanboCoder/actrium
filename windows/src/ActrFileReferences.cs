using Microsoft.Win32.SafeHandles;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text.Json;

namespace Actrium.Windows;

internal sealed class ActrFileReferences : IDisposable
{
    internal const int ReadChunkBytes = 256 * 1024;
    private const long MaximumFileSize = 9_007_199_254_740_991;
    private const int MaximumFiles = 64;
    private const int MaximumOperations = 12;
    private static readonly SemaphoreSlim GlobalOperations = new(24, 24);
    private readonly Dictionary<Guid, SelectedFile> files = new();
    private readonly object gate = new();
    private int operations;
    private bool disposed;

    internal sealed record Metadata(Guid FileId, string Name, long Size, string Type);

    public static Guid ReadId(JsonElement input)
    {
        if (!input.TryGetProperty("fileId", out var value) || value.ValueKind != JsonValueKind.String
            || value.GetString() is not { Length: 36 } text || !Guid.TryParseExact(text, "D", out var id))
            throw new InvalidDataException("Invalid selected ACTR file ID.");
        return id;
    }

    public Metadata[] Select(string[] paths)
    {
        var selected = new List<SelectedFile>(paths.Length);
        try
        {
            foreach (var path in paths)
                selected.Add(Open(path));
            lock (gate)
            {
                ObjectDisposedException.ThrowIf(disposed, this);
                if (selected.Count > MaximumFiles - files.Count)
                    throw new IOException("Release some selected ACTR files before selecting more.");
                foreach (var file in selected)
                    files.Add(file.Info.FileId, file);
            }
        }
        catch
        {
            foreach (var file in selected)
                file.Handle.Dispose();
            throw;
        }
        return selected.Select(file => file.Info).ToArray();
    }

    public Lease Acquire(Guid id)
    {
        lock (gate)
        {
            ObjectDisposedException.ThrowIf(disposed, this);
            if (!files.TryGetValue(id, out var file))
                throw new FileNotFoundException("This ACTR document does not own the selected file.");
            if (operations == MaximumOperations || !GlobalOperations.Wait(0))
                throw new IOException("Too many selected ACTR file operations are in progress.");
            operations++;
            file.Uses++;
            return new Lease(this, file);
        }
    }

    public void RequireCurrent(Guid id)
    {
        lock (gate)
        {
            ObjectDisposedException.ThrowIf(disposed, this);
            if (!files.ContainsKey(id))
                throw new FileNotFoundException("This ACTR document no longer owns the selected file.");
        }
    }

    public void Release(Guid id)
    {
        lock (gate)
        {
            if (files.Remove(id, out var file))
                Remove(file);
        }
    }

    public void Dispose()
    {
        lock (gate)
        {
            disposed = true;
            foreach (var file in files.Values)
                Remove(file);
            files.Clear();
        }
    }

    private static SelectedFile Open(string path)
    {
        SafeFileHandle? handle = null;
        var opened = false;
        try
        {
            // Keep the selected bytes stable even if the path is renamed or replaced.
            const FileShare share = FileShare.Read | FileShare.Delete;
            const FileOptions options = FileOptions.Asynchronous | FileOptions.RandomAccess;
            if (OperatingSystem.IsWindows())
            {
                handle = CreateFile(WindowsFilePath(path), GenericRead, share, 0, FileMode.Open,
                    (uint)options | OpenReparsePoint | AnonymousSecurityQos, 0);
                RequireRegularWindowsFile(handle);
            }
            else
            {
                handle = File.OpenHandle(path, FileMode.Open, FileAccess.Read, share, options);
            }
            var size = RandomAccess.GetLength(handle);
            if (size is < 0 or > MaximumFileSize)
                throw new IOException("The selected ACTR file size is unavailable.");
            var info = new Metadata(Guid.NewGuid(), Path.GetFileName(path), size, MediaType(path));
            var selected = new SelectedFile(handle, info, File.GetLastWriteTimeUtc(handle));
            opened = true;
            return selected;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            throw new IOException("The selected ACTR file is unavailable.", error);
        }
        finally
        {
            if (!opened) handle?.Dispose();
        }
    }

    private static string WindowsFilePath(string path)
    {
        var fullPath = Path.GetFullPath(path);
        if (fullPath.StartsWith(@"\\?\", StringComparison.Ordinal)
            || fullPath.StartsWith(@"\\.\", StringComparison.Ordinal))
            return fullPath;
        return fullPath.StartsWith(@"\\", StringComparison.Ordinal)
            ? @"\\?\UNC\" + fullPath[2..]
            : @"\\?\" + fullPath;
    }

    private static void RequireRegularWindowsFile(SafeFileHandle handle)
    {
        if (handle.IsInvalid || !GetFileInformationByHandleEx(handle, FileAttributeTagInfoClass,
                out var info, (uint)Marshal.SizeOf<FileAttributeTagInfo>()))
            throw new IOException("Could not open or inspect the selected file.",
                new Win32Exception(Marshal.GetLastPInvokeError()));
        if ((info.Attributes & (FileAttributes.ReparsePoint | FileAttributes.Directory | FileAttributes.Device)) != 0)
            throw new IOException("The selected ACTR path must be a regular file.");
    }

    private const uint GenericRead = 0x80000000;
    private const uint OpenReparsePoint = 0x00200000;
    private const uint AnonymousSecurityQos = 0x00100000;
    private const int FileAttributeTagInfoClass = 9;

    [StructLayout(LayoutKind.Sequential)]
    private struct FileAttributeTagInfo
    {
        public FileAttributes Attributes;
        public uint ReparseTag;
    }

    [DllImport("kernel32.dll", EntryPoint = "CreateFileW", CharSet = CharSet.Unicode,
        ExactSpelling = true, SetLastError = true)]
    private static extern SafeFileHandle CreateFile(string path, uint access, FileShare share,
        nint securityAttributes, FileMode mode, uint flags, nint template);

    [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetFileInformationByHandleEx(SafeFileHandle handle, int informationClass,
        out FileAttributeTagInfo information, uint size);

    private static void Remove(SelectedFile file)
    {
        file.Removed = true;
        if (file.Uses == 0)
            file.Handle.Dispose();
    }

    private void ReleaseOperation(SelectedFile file)
    {
        lock (gate)
        {
            if (--file.Uses == 0 && file.Removed)
                file.Handle.Dispose();
            operations--;
            GlobalOperations.Release();
        }
    }

    private static string MediaType(string path) => Path.GetExtension(path).ToLowerInvariant() switch
    {
        ".png" => "image/png", ".jpg" or ".jpeg" => "image/jpeg", ".gif" => "image/gif",
        ".bmp" => "image/bmp", ".webp" => "image/webp", ".tif" or ".tiff" => "image/tiff",
        ".heic" => "image/heic", ".heif" => "image/heif", ".avif" => "image/avif",
        ".ico" => "image/vnd.microsoft.icon", ".svg" => "image/svg+xml",
        ".pdf" => "application/pdf", ".txt" => "text/plain", ".md" => "text/markdown",
        ".csv" => "text/csv", ".json" => "application/json", ".html" or ".htm" => "text/html",
        ".doc" => "application/msword", ".xls" => "application/vnd.ms-excel",
        ".ppt" => "application/vnd.ms-powerpoint",
        ".docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ".zip" => "application/zip",
        _ => "",
    };

    internal sealed class SelectedFile(SafeFileHandle handle, Metadata info, DateTime lastWrite)
    {
        internal SafeFileHandle Handle { get; } = handle;
        internal Metadata Info { get; } = info;
        internal int Uses { get; set; }
        internal bool Removed { get; set; }

        internal void CheckUnchanged()
        {
            if (RandomAccess.GetLength(Handle) != Info.Size || File.GetLastWriteTimeUtc(Handle) != lastWrite)
                throw new IOException("The selected ACTR file changed. Select it again.");
        }
    }

    internal sealed class Lease(ActrFileReferences owner, SelectedFile selected) : IDisposable
    {
        private SelectedFile? file = selected;
        public long Size => Current.Info.Size;

        private SelectedFile Current => file ?? throw new ObjectDisposedException(nameof(Lease));

        public Stream OpenImageStream(CancellationToken cancellation) => new SelectedFileStream(Current, cancellation);

        public void CheckUnchanged() => Current.CheckUnchanged();

        public async Task<byte[]> ReadAsync(long offset, int count, CancellationToken cancellation)
        {
            var source = Current;
            if (offset < 0 || offset > source.Info.Size || count is < 0 or > ReadChunkBytes)
                throw new InvalidDataException("Invalid selected ACTR file read range.");
            cancellation.ThrowIfCancellationRequested();
            source.CheckUnchanged();
            var data = new byte[(int)Math.Min(count, source.Info.Size - offset)];
            for (var read = 0; read < data.Length;)
            {
                var received = await RandomAccess.ReadAsync(source.Handle, data.AsMemory(read), offset + read, cancellation)
                    .ConfigureAwait(false);
                if (received == 0)
                    throw new IOException("The selected ACTR file changed. Select it again.");
                read += received;
            }
            source.CheckUnchanged();
            return data;
        }

        public void Dispose()
        {
            if (Interlocked.Exchange(ref file, null) is { } source)
                owner.ReleaseOperation(source);
        }
    }

    private sealed class SelectedFileStream(SelectedFile file, CancellationToken cancellation) : Stream
    {
        private long position;

        public override bool CanRead => true;
        public override bool CanSeek => true;
        public override bool CanWrite => false;
        public override long Length => file.Info.Size;
        public override long Position
        {
            get => position;
            set
            {
                ArgumentOutOfRangeException.ThrowIfNegative(value);
                position = value;
            }
        }

        public override int Read(byte[] buffer, int offset, int count) => Read(buffer.AsSpan(offset, count));

        public override int Read(Span<byte> buffer)
        {
            cancellation.ThrowIfCancellationRequested();
            if (Position >= Length)
                return 0;
            var count = RandomAccess.Read(file.Handle, buffer[..(int)Math.Min(buffer.Length, Length - Position)], Position);
            Position += count;
            return count;
        }

        public override long Seek(long offset, SeekOrigin origin)
        {
            Position = checked(offset + (origin switch
            {
                SeekOrigin.Begin => 0,
                SeekOrigin.Current => Position,
                SeekOrigin.End => Length,
                _ => throw new ArgumentOutOfRangeException(nameof(origin)),
            }));
            return Position;
        }

        public override void Flush() { }
        public override void SetLength(long value) => throw new NotSupportedException();
        public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException();
    }
}
