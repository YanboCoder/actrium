using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace Actrium.Windows;

internal sealed class ActrWindowsHost(
    Form owner, Control surface, VerifiedActrLaunch package, string profile, Func<bool> isActive,
    Action<string> setTitle) : IDisposable
{
    private static readonly Dictionary<string, string> PermissionLabels = new()
    {
        ["host:clipboard.write"] = "write to the clipboard",
        ["host:file-import.pick"] = "open the file picker",
        ["host:file-export.save"] = "save a file",
    };
    private readonly SynchronizationContext ui = SynchronizationContext.Current
        ?? throw new InvalidOperationException("The Windows Host requires the browser UI thread.");
    private readonly Dictionary<string, string> grants = new();
    private readonly ActrWindowsFiles files = new(owner, profile);
    private GuestMenuHandle? menu;
    private bool prompting;
    private bool disposed;
    private int revision = 1;
    public ActrFileReferences FileReferences => files.References;

    public bool Handles(string? method) => method is "permission.request" or "clipboard.write" or "menu.show"
        or "file.pick" or "file.cached" or "file.access" or "file.save" or "asset.image" or "tab.title";

    public Task<object?> ReceiveAsync(string method, JsonElement input, CancellationToken cancellation) => method switch
    {
        "asset.image" => ReadImageAsync(input, cancellation),
        "file.access" => AccessFileAsync(input, cancellation),
        _ => OnUiAsync(() => DispatchAsync(method, input, cancellation), cancellation),
    };

    private async Task<object?> DispatchAsync(string method, JsonElement input, CancellationToken cancellation)
    {
        ObjectDisposedException.ThrowIf(disposed, this);
        if (method == "tab.title")
        {
            RequireCapability("host:tab.setTitle");
            var title = ReadString(input, "title", 256, allowEmpty: true);
            if (Encoding.UTF8.GetByteCount(title) > 256 || title.Any(char.IsControl))
                throw new InvalidDataException("The ACTR tab title is invalid.");
            setTitle(title);
            return null;
        }
        RequireActive();
        switch (method)
        {
            case "permission.request": return RequestGrant(input);
            case "menu.show": return ShowMenu(input, cancellation);
            case "clipboard.write":
                RequireGrant("host:clipboard.write");
                var text = ReadString(input, "text", 64 * 1024, allowEmpty: true);
                if (text.Length == 0) Clipboard.Clear();
                else Clipboard.SetText(text);
                return null;
            case "file.pick":
                RequireGrant("host:file-import.pick");
                return await files.PickAsync(input, RequireActive, cancellation);
            case "file.cached":
                return CachedFile(input);
            case "file.save":
                RequireGrant("host:file-export.save");
                return files.Save(input, RequireActive);
            default: throw new InvalidDataException("Unknown Windows Host operation.");
        }
    }

    private async Task<object?> ReadImageAsync(JsonElement input, CancellationToken cancellation)
    {
        var relative = ReadString(input, "path", 1024);
        if (relative.StartsWith("./", StringComparison.Ordinal)) relative = relative[2..];
        var type = Path.GetExtension(relative).ToLowerInvariant() switch
        {
            ".png" => "png", ".jpg" or ".jpeg" => "jpeg", ".gif" => "gif", ".webp" => "webp", ".bmp" => "bmp",
            _ => throw new InvalidDataException("Unsupported ACTR image asset format."),
        };
        var entryDirectory = Path.GetDirectoryName(package.Entry) ?? "";
        var path = ActrPackageLoader.ResolveEntryPath(Path.Combine(package.ContentRoot, entryDirectory), relative);
        await using var stream = File.OpenRead(path);
        var size = stream.Length;
        if (size is <= 0 or > 7 * 1024 * 1024)
            throw new InvalidDataException("The ACTR image asset is empty or exceeds 7 MiB.");
        var bytes = new byte[(int)size];
        await stream.ReadExactlyAsync(bytes, cancellation);
        return $"data:image/{type};base64,{Convert.ToBase64String(bytes)}";
    }

    private object RequestGrant(JsonElement input)
    {
        var capability = ReadString(input, "capability", 80);
        RequireCapability(capability);
        if (!PermissionLabels.TryGetValue(capability, out var label))
            throw new InvalidDataException("The Windows Host cannot grant this capability.");
        if (!grants.ContainsKey(capability))
        {
            if (prompting) throw new InvalidOperationException("Another ACTR permission prompt is open.");
            prompting = true;
            try
            {
                var answer = MessageBox.Show(owner, $"Allow {package.Title} to {label} in this tab?",
                    "ACTR permission", MessageBoxButtons.YesNo, MessageBoxIcon.Question, MessageBoxDefaultButton.Button2);
                RequireActive();
                grants.Add(capability, answer == DialogResult.Yes ? "granted" : "denied");
                revision++;
            }
            finally { prompting = false; }
        }
        return new { revision, grants = new Dictionary<string, string>(grants) };
    }

    private void RequireActive()
    {
        if (disposed || !isActive())
            throw new InvalidOperationException("The Windows Host operation requires the active ACTR tab.");
    }

    private void RequireCapability(string capability)
    {
        var separator = capability.LastIndexOf('.');
        if (!package.Declares(capability) && (separator < 0 || !package.Declares(capability[..separator])))
            throw new InvalidOperationException("This Windows Host capability was not declared by the signed Front.");
    }

    private void RequireGrant(string capability)
    {
        RequireCapability(capability);
        if (grants.GetValueOrDefault(capability) != "granted")
            throw new InvalidOperationException("This Windows Host capability was not granted for this tab.");
    }

    private object? CachedFile(JsonElement input)
    {
        var action = ReadString(input, "action", 8);
        RequireGrant("host:file-import.pick");
        if (action == "preview") RequireCapability("host:file-import.openPreview");
        if (action == "release") RequireCapability("host:file-import.release");
        return files.Cached(action, ReadString(input, "fileId", 40));
    }

    private async Task<object?> AccessFileAsync(JsonElement input, CancellationToken cancellation)
    {
        var operation = ReadString(input, "operation", 9);
        var fileId = ActrFileReferences.ReadId(input);
        RequireCapability(operation switch
        {
            "read" => "host:file-import.read",
            "image" => "host:file-import.openPreview",
            "thumbnail" => "host:file-import.thumbnail",
            "release" => "host:file-import.release",
            _ => throw new InvalidDataException("Unknown ACTR file reference operation."),
        });
        if (operation == "release")
        {
            FileReferences.Release(fileId);
            return null;
        }

        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(cancellation);
        deadline.CancelAfter(TimeSpan.FromSeconds(30));
        var file = FileReferences.Acquire(fileId);
        try
        {
            var read = operation == "read"
                ? ReadSelectedFileAsync(input, file, deadline.Token)
                : ActrSelectedFileImage.RenderAsync(file, operation == "thumbnail", deadline.Token);
            var bytes = await read.ConfigureAwait(false);
            deadline.Token.ThrowIfCancellationRequested();
            FileReferences.RequireCurrent(fileId);
            // Count the operation while the reply waits for the renderer pipe.
            return new ActrRendererReply(bytes is null ? null : Convert.ToBase64String(bytes), file);
        }
        catch
        {
            file.Dispose();
            throw;
        }
    }

    private static async Task<byte[]?> ReadSelectedFileAsync(JsonElement input, ActrFileReferences.Lease file, CancellationToken cancellation)
    {
        if (!input.TryGetProperty("offset", out var value) || value.ValueKind != JsonValueKind.Number
            || !value.TryGetInt64(out var offset))
            throw new InvalidDataException("Invalid selected ACTR file read offset.");
        return await file.ReadAsync(offset, ActrFileReferences.ReadChunkBytes, cancellation).ConfigureAwait(false);
    }

    private string? ShowMenu(JsonElement input, CancellationToken cancellation)
    {
        if (menu is not null) throw new InvalidOperationException("An ACTR menu is already open.");
        var items = input.GetProperty("items");
        if (items.ValueKind != JsonValueKind.Array || items.GetArrayLength() is < 1 or > 128)
            throw new InvalidDataException("Invalid ACTR menu items.");
        var selected = input.TryGetProperty("selectedValue", out var selection) ? selection.GetString() : null;
        using var popup = CreatePopupMenu();
        if (popup.IsInvalid) throw new Win32Exception(Marshal.GetLastPInvokeError(), "Could not create the ACTR menu.");
        var values = new List<string>(items.GetArrayLength());
        foreach (var item in items.EnumerateArray())
        {
            var value = ReadString(item, "value", 1024, allowEmpty: true);
            var label = ReadString(item, "label", 1024, allowEmpty: true).Replace("&", "&&");
            var flags = (ReadOptionalBool(item, "disabled") ? MenuGrayed : 0) | (value == selected ? MenuChecked : 0);
            values.Add(value);
            if (!AppendMenuW(popup, flags, (nuint)values.Count, label))
                throw new Win32Exception(Marshal.GetLastPInvokeError(), "Could not add an ACTR menu item.");
        }
        var anchor = input.GetProperty("anchor");
        var scale = surface.DeviceDpi / 96.0;
        var x = ReadCoordinate(anchor, "x", surface.Width / scale);
        var y = ReadCoordinate(anchor, "y", surface.Height / scale);
        var height = ReadCoordinate(anchor, "height", surface.Height / scale);
        var point = surface.PointToScreen(new Point((int)(x * scale), Math.Min(surface.Height, (int)((y + height) * scale))));
        var ownerWindow = owner.Handle;
        if (GetForegroundWindow() != ownerWindow) return null;
        menu = popup;
        try
        {
            using var registration = cancellation.Register(() => ui.Post(_ =>
            {
                if (ReferenceEquals(menu, popup)) Deactivate();
            }, null));
            cancellation.ThrowIfCancellationRequested();
            // Native menu tracking also sees clicks dispatched to the separate Guest process.
            var command = TrackPopupMenuEx(popup, MenuReturnCommand | MenuNoNotify, point.X, point.Y, ownerWindow, IntPtr.Zero);
            var error = Marshal.GetLastPInvokeError();
            cancellation.ThrowIfCancellationRequested();
            if (command == 0 && error != 0) throw new Win32Exception(error, "Could not track the ACTR menu.");
            return command == 0 ? null : values[(int)command - 1];
        }
        finally { menu = null; }
    }

    private static double ReadCoordinate(JsonElement input, string name, double upperBound)
    {
        var value = input.GetProperty(name).GetDouble();
        if (!double.IsFinite(value)) throw new InvalidDataException("Invalid ACTR menu anchor.");
        return Math.Clamp(value, 0, Math.Max(upperBound, 0));
    }

    private async Task<object?> OnUiAsync(Func<Task<object?>> operation, CancellationToken cancellation)
    {
        var completion = new TaskCompletionSource<object?>(TaskCreationOptions.RunContinuationsAsynchronously);
        ui.Post(async _ =>
        {
            try
            {
                cancellation.ThrowIfCancellationRequested();
                completion.TrySetResult(await operation());
            }
            catch (Exception error) { completion.TrySetException(error); }
        }, null);
        return await completion.Task.WaitAsync(cancellation).ConfigureAwait(false);
    }

    public void Deactivate()
    {
        if (menu is not null) EndMenu();
    }

    public void Dispose()
    {
        if (disposed) return;
        disposed = true;
        try { Deactivate(); }
        finally { files.Dispose(); }
    }

    internal static string ReadString(JsonElement input, string name, int limit, bool allowEmpty = false)
    {
        if (!input.TryGetProperty(name, out var field) || field.ValueKind != JsonValueKind.String
            || field.GetString() is not { } text || text.Length > limit || (!allowEmpty && text.Length == 0))
            throw new InvalidDataException($"Invalid Windows Host argument: {name}.");
        return text;
    }

    internal static bool ReadOptionalBool(JsonElement input, string name) =>
        input.TryGetProperty(name, out var field) && field.GetBoolean();

    private const uint MenuGrayed = 1;
    private const uint MenuChecked = 8;
    private const uint MenuNoNotify = 0x80;
    private const uint MenuReturnCommand = 0x100;

    private sealed class GuestMenuHandle() : SafeHandleZeroOrMinusOneIsInvalid(ownsHandle: true)
    {
        protected override bool ReleaseHandle() => DestroyMenu(handle);
    }

    [DllImport("user32", SetLastError = true)]
    private static extern GuestMenuHandle CreatePopupMenu();

    [DllImport("user32", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    private static extern bool AppendMenuW(GuestMenuHandle menu, uint flags, nuint id, string label);

    [DllImport("user32", SetLastError = true)]
    private static extern uint TrackPopupMenuEx(GuestMenuHandle menu, uint flags, int x, int y, IntPtr window, IntPtr parameters);

    [DllImport("user32")]
    private static extern bool DestroyMenu(IntPtr menu);

    [DllImport("user32")]
    private static extern bool EndMenu();

    [DllImport("user32")]
    private static extern IntPtr GetForegroundWindow();
}
