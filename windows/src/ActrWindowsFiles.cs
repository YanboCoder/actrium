using System.Text.Json;
using System.Text.RegularExpressions;
using static Actrium.Windows.ActrWindowsHost;

namespace Actrium.Windows;

internal sealed class ActrWindowsFiles(Form owner, string profile) : IDisposable
{
    private const int MaximumBytes = 7 * 1024 * 1024;
    private const int MaximumCachedBytes = 4 * MaximumBytes;
    private static readonly string[] ImageExtensions = [".png", ".jpg", ".jpeg", ".gif", ".bmp", ".webp"];
    private readonly string directory = Path.Combine(profile, "actr", "attachments", Guid.NewGuid().ToString("N"));
    private readonly Dictionary<string, (string Path, int Size, bool CanPreview)> cached = new();
    private bool picking;

    public ActrFileReferences References { get; } = new();

    public async Task<object> PickAsync(JsonElement input, Action requireActive, CancellationToken cancellation)
    {
        if (picking) throw new InvalidOperationException("An ACTR file picker is already open.");
        picking = true;
        try { return await SelectAsync(input, requireActive, cancellation); }
        finally { picking = false; }
    }

    private async Task<object> SelectAsync(JsonElement input, Action requireActive, CancellationToken cancellation)
    {
        var source = ReadString(input, "source", 6);
        if (source is not ("photos" or "files")) throw new InvalidDataException("Invalid file picker source.");
        var cache = ReadOptionalBool(input, "cache");
        var reference = ReadOptionalBool(input, "reference");
        if (cache && reference) throw new InvalidDataException("Select one ACTR file representation.");
        using var dialog = new OpenFileDialog
        {
            Multiselect = ReadOptionalBool(input, "multiple"),
            Filter = FileFilter(source, input.GetProperty("accept")),
            CheckFileExists = true,
            RestoreDirectory = true,
        };
        if (dialog.ShowDialog(owner) != DialogResult.OK) return new { files = Array.Empty<object>() };
        cancellation.ThrowIfCancellationRequested();
        requireActive();
        var paths = dialog.FileNames;
        if (paths.Length > 32) throw new IOException("Select at most 32 ACTR attachments.");
        if (!reference) return new { files = SelectLegacy(paths, cache) };

        var selected = await Task.Run(() => References.Select(paths), cancellation);
        try
        {
            cancellation.ThrowIfCancellationRequested();
            requireActive();
            return new { files = selected };
        }
        catch
        {
            foreach (var file in selected) References.Release(file.FileId);
            throw;
        }
    }

    private List<object> SelectLegacy(string[] paths, bool cache)
    {
        var attachments = new List<object>();
        var added = new List<string>();
        var remaining = MaximumBytes;
        try
        {
            foreach (var path in paths)
            {
                var bytes = ReadFile(path, remaining);
                remaining -= bytes.Length;
                var name = Path.GetFileName(path);
                if (!cache) attachments.Add(new { name, base64 = Convert.ToBase64String(bytes) });
                else attachments.Add(Cache(name, bytes, added));
            }
        }
        catch
        {
            foreach (var id in added) Release(id);
            throw;
        }
        return attachments;
    }

    private object Cache(string name, byte[] bytes, List<string> added)
    {
        if (cached.Count >= 64 || cached.Values.Sum(x => x.Size) + bytes.Length > MaximumCachedBytes)
            throw new IOException("This ACTR tab's attachment cache is full.");
        var fileId = Guid.NewGuid().ToString("D");
        var extension = Path.GetExtension(name);
        var canPreview = ImageExtensions.Contains(extension, StringComparer.OrdinalIgnoreCase);
        Directory.CreateDirectory(directory);
        var path = Path.Combine(directory, fileId + (canPreview ? extension : ""));
        cached.Add(fileId, (path, bytes.Length, canPreview));
        added.Add(fileId);
        File.WriteAllBytes(path, bytes);
        return new { fileId, name, size = bytes.Length, canPreview };
    }

    public object? Cached(string action, string id)
    {
        if (action == "release") { Release(id); return null; }
        if (!cached.TryGetValue(id, out var file))
            throw new FileNotFoundException("This ACTR tab does not own the attachment.");
        if (action != "preview" || !file.CanPreview)
            throw new InvalidDataException("This ACTR attachment cannot be previewed.");
        return new Uri(file.Path).AbsoluteUri;
    }

    private void Release(string id)
    {
        if (!cached.TryGetValue(id, out var file)) return;
        File.Delete(file.Path);
        cached.Remove(id);
    }

    public object Save(JsonElement input, Action requireActive)
    {
        var name = ReadString(input, "name", 255);
        if (name is "." or ".." || name.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0)
            throw new InvalidDataException("The ACTR export requires a file name.");
        var data = Convert.FromBase64String(ReadString(input, "base64", 4 * ((MaximumBytes + 2) / 3), allowEmpty: true));
        if (data.Length > MaximumBytes) throw new IOException("The ACTR export exceeds 7 MiB.");
        using var dialog = new SaveFileDialog { FileName = name, AddExtension = false, RestoreDirectory = true };
        var saved = dialog.ShowDialog(owner) == DialogResult.OK;
        if (saved)
        {
            requireActive();
            var temporary = Path.Combine(Path.GetDirectoryName(dialog.FileName)!, "." + Guid.NewGuid().ToString("N") + ".tmp");
            var stream = new FileStream(temporary, FileMode.CreateNew, FileAccess.Write, FileShare.None);
            try
            {
                using (stream) stream.Write(data);
                File.Move(temporary, dialog.FileName, overwrite: true);
            }
            finally { File.Delete(temporary); }
        }
        return new { saved };
    }

    private static string FileFilter(string source, JsonElement accepts)
    {
        if (accepts.ValueKind != JsonValueKind.Array || accepts.GetArrayLength() > 64)
            throw new InvalidDataException("Invalid ACTR file filters.");
        var extensions = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        if (source == "photos") extensions.UnionWith(ImageExtensions);
        foreach (var item in accepts.EnumerateArray())
        {
            var value = item.GetString() ?? throw new InvalidDataException("Invalid ACTR file filter.");
            if (value == "image/*") extensions.UnionWith(ImageExtensions);
            else if (value == "image/jpeg") extensions.UnionWith([".jpg", ".jpeg"]);
            else if (value == "text/plain") extensions.Add(".txt");
            else if (value == "application/pdf") extensions.Add(".pdf");
            else if (Regex.IsMatch(value, @"\A\.[A-Za-z0-9]{1,12}\z", RegexOptions.CultureInvariant)) extensions.Add(value);
        }
        return extensions.Count == 0 ? "All files|*.*" : "Supported files|" + string.Join(';', extensions.Select(ext => "*" + ext));
    }

    private static byte[] ReadFile(string path, int remaining)
    {
        using var input = File.OpenRead(path);
        var length = input.Length;
        if (length > remaining) throw new IOException("Selected ACTR attachments exceed 7 MiB.");
        var data = new byte[(int)length];
        input.ReadExactly(data);
        return data;
    }

    public void Dispose()
    {
        References.Dispose();
        if (Directory.Exists(directory)) Directory.Delete(directory, recursive: true);
        cached.Clear();
    }
}
