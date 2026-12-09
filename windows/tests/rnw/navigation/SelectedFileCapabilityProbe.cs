using System.Collections;
using System.Text.Json;

internal static class SelectedFileCapabilityProbe
{
    public static async Task RunAsync(Form form, string profile)
    {
        var path = Path.Combine(profile, "file-access-probe.txt");
        await File.WriteAllTextAsync(path, "Selected file");
        await VerifyOperationAsync(form, profile, path, "host:file-import.openPreview", "image", "thumbnail");
        await VerifyOperationAsync(form, profile, path, "host:file-import.thumbnail", "thumbnail", "image");
        Console.WriteLine("[ok] Windows Host requires the signed manifest capability for previews and thumbnails");
    }

    private static async Task VerifyOperationAsync(Form form, string profile, string path,
        string capability, string allowed, string denied)
    {
        var assembly = form.GetType().Assembly;
        var packageType = assembly.GetType("Actrium.Windows.VerifiedActrLaunch", throwOnError: true)!;
        string[] capabilities = ["host:file-import.pick", capability];
        using var package = (IDisposable)Activator.CreateInstance(packageType,
            ["probe", "File capability probe", "", "", "", "", "", "", capabilities, null, "", null, ""])!;
        var hostType = assembly.GetType("Actrium.Windows.ActrWindowsHost", throwOnError: true)!;
        using var host = (IDisposable)Activator.CreateInstance(hostType,
            [form, form, package, profile, (Func<bool>)(() => true), (Action<string>)(_ => { })])!;
        var references = hostType.GetProperty("FileReferences")!.GetValue(host)!;
        var files = (IEnumerable)references.GetType().GetMethod("Select")!.Invoke(references, [new[] { path }])!;
        var file = files.Cast<object>().Single();
        var fileId = (Guid)file.GetType().GetProperty("FileId")!.GetValue(file)!;
        var receive = hostType.GetMethod("ReceiveAsync")!;
        Task<object?> Access(string operation) => (Task<object?>)receive.Invoke(host,
            ["file.access", JsonSerializer.SerializeToElement(new { operation, fileId }), CancellationToken.None])!;

        try
        {
            using var response = await Access(denied) as IDisposable;
            throw new InvalidOperationException($"Undeclared {denied} operation succeeded.");
        }
        catch (InvalidOperationException error) when (error.Message.Contains("not declared", StringComparison.Ordinal))
        {
        }

        using var permitted = await Access(allowed) as IDisposable;
        if (permitted is null)
            throw new InvalidOperationException($"Declared {allowed} operation did not return a file reply.");
    }
}
