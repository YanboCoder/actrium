using Actrium.Windows;

internal static class ActrFileReferenceTests
{
    internal static async Task RunAsync()
    {
        var root = Directory.CreateTempSubdirectory("actrium-selected-files-");
        try
        {
            var path = Path.Combine(root.FullName, "attachment.txt");
            const int size = 16 * 1024 * 1024;
            await using (var file = File.Create(path))
            {
                file.SetLength(size);
                file.Position = size - 1;
                file.WriteByte(42);
            }

            using var document = new ActrFileReferences();
            using var other = new ActrFileReferences();
            if (OperatingSystem.IsWindows())
                RejectFileSymlink(document, path, Path.Combine(root.FullName, "attachment-link.txt"));
            Reject<IOException>(() => document.Select([path, Path.Combine(root.FullName, "missing.txt")]));
            using (File.Open(path, FileMode.Open, FileAccess.Read, FileShare.None)) { }
            if (OperatingSystem.IsWindows())
            {
                using var writer = File.Open(path, FileMode.Open, FileAccess.Write, FileShare.ReadWrite | FileShare.Delete);
                Reject<IOException>(() => document.Select([path]));
            }
            var selected = document.Select([path]).Single();
            Check(selected is { Name: "attachment.txt", Size: size, Type: "text/plain" });
            Reject<FileNotFoundException>(() => other.Acquire(selected.FileId));

            using var upload = document.Acquire(selected.FileId);
            Check((await upload.ReadAsync(0, ActrFileReferences.ReadChunkBytes, default)).Length == 256 * 1024);
            if (OperatingSystem.IsWindows())
                Reject<IOException>(() => RewriteLastByte(path, size));
            await RejectAsync<InvalidDataException>(() => upload.ReadAsync(size + 1, 1, default));
            Check((await upload.ReadAsync(size - 1, 2, default)).SequenceEqual(new byte[] { 42 }));
            using var cancelled = new CancellationTokenSource();
            cancelled.Cancel();
            await RejectAsync<OperationCanceledException>(() => upload.ReadAsync(0, 1, cancelled.Token));

            document.Release(selected.FileId);
            document.Release(selected.FileId);
            Reject<FileNotFoundException>(() => document.Acquire(selected.FileId));
            var renamed = Path.Combine(root.FullName, "renamed.txt");
            File.Move(path, renamed);
            await File.WriteAllTextAsync(path, "Replacement");
            Check((await upload.ReadAsync(size - 1, 1, default)).Single() == 42);
            if (OperatingSystem.IsWindows())
                Reject<IOException>(() => RewriteLastByte(renamed, size));
            upload.Dispose();
            RewriteLastByte(renamed, size);

            var reopened = document.Select([renamed]).Single();
            using (var reading = document.Acquire(reopened.FileId))
                Check((await reading.ReadAsync(size - 1, 1, default)).Single() == 99);
            document.Dispose();
            Reject<ObjectDisposedException>(() => document.Acquire(reopened.FileId));
        }
        finally
        {
            root.Delete(recursive: true);
        }
    }

    private static void RejectFileSymlink(ActrFileReferences document, string target, string link)
    {
        try
        {
            File.CreateSymbolicLink(link, target);
        }
        catch (IOException error) when ((error.HResult & 0xffff) == 1314)
        {
            // Windows may require Developer Mode or the create-symlink privilege.
            return;
        }
        Reject<IOException>(() => document.Select([link]));
    }

    private static void RewriteLastByte(string path, long size)
    {
        using var writer = File.Open(path, FileMode.Open, FileAccess.Write, FileShare.ReadWrite | FileShare.Delete);
        writer.Position = size - 1;
        writer.WriteByte(99);
        Check(writer.Length == size);
    }

    private static void Check(bool condition)
    {
        if (!condition) throw new InvalidOperationException("Unexpected selected-file result.");
    }

    private static void Reject<T>(Action action) where T : Exception
    {
        try { action(); }
        catch (T) { return; }
        throw new InvalidOperationException($"Expected {typeof(T).Name}.");
    }

    private static async Task RejectAsync<T>(Func<Task<byte[]>> action) where T : Exception
    {
        try { await action(); }
        catch (T) { return; }
        throw new InvalidOperationException($"Expected {typeof(T).Name}.");
    }
}
