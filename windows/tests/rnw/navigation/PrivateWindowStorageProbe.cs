using System.Diagnostics;
using System.Reflection;
using System.Text.Json;
using Microsoft.Data.Sqlite;
using Microsoft.Web.WebView2.WinForms;

internal static class PrivateWindowStorageProbe
{
    private const BindingFlags PrivateInstance = BindingFlags.Instance | BindingFlags.NonPublic;

    public static int Run(Assembly host, string profileVariable)
    {
        var root = Directory.CreateTempSubdirectory("actrium-private-close-");
        var previousRoot = Environment.GetEnvironmentVariable(profileVariable);
        Environment.SetEnvironmentVariable(profileVariable, root.FullName);
        try
        {
            return RunWithProfile(host, root.FullName);
        }
        finally
        {
            Environment.SetEnvironmentVariable(profileVariable, previousRoot);
            SqliteConnection.ClearAllPools();
            root.Delete(recursive: true);
        }
    }

    private static int RunWithProfile(Assembly host, string root)
    {
        ApplicationConfiguration.Initialize();
        Type HostType(string name) => host.GetType("Actrium.Windows." + name, throwOnError: true)!;
        var options = HostType("WindowsStartupOptions").GetMethod("FromArgs")!.Invoke(null, [new[] { "--private" }]);
        using var context = (ApplicationContext)Activator.CreateInstance(HostType("BrowserApplicationContext"), options)!;
        var form = Application.OpenForms.Cast<Form>().Single();
        var profile = (string)form.GetType().GetField("userDataFolder", PrivateInstance)!.GetValue(form)!;
        var result = 1;
        form.BeginInvoke(async () =>
        {
            try
            {
                await VerifyCloseAsync(form, root, profile, HostType);
                result = 0;
            }
            catch (Exception error)
            {
                Console.Error.WriteLine(error);
            }
            finally
            {
                if (!form.IsDisposed)
                    form.Close();
            }
        });
        Application.Run(context);
        if (Directory.Exists(profile))
        {
            Console.Error.WriteLine("The private profile remained on disk after direct window close.");
            return 1;
        }
        if (result == 0)
            Console.WriteLine("[ok] direct private window close drains Guest storage and removes its profile");
        return result;
    }

    private static async Task VerifyCloseAsync(Form form, string root, string profile, Func<string, Type> hostType)
    {
        var formType = form.GetType();
        var tab = formType.GetField("activeTab", PrivateInstance)!.GetValue(form)!;
        var webView = (WebView2)tab.GetType().GetProperty("WebView")!.GetValue(tab)!;
        var timer = Stopwatch.StartNew();
        while (webView.CoreWebView2 is null && timer.Elapsed < TimeSpan.FromSeconds(15))
            await Task.Delay(20);
        if (webView.CoreWebView2 is null)
            throw new TimeoutException("The private WebView did not initialize.");

        var package = Activator.CreateInstance(hostType("VerifiedActrLaunch"),
            ["test/guest@1.0.0", "Guest", "guest.js", "fingerprint", "signer", "digest", "", Path.Combine(root, "content"),
                new[] { "host:local-storage" }, null, "", null, "key"])!;
        var storageType = hostType("ActrTabStorage");
        using var storage = (IDisposable?)storageType.GetMethod("Prepare")!.Invoke(null, [root, profile, package, null])
            ?? throw new InvalidOperationException("The private storage probe requires the Core bindings.");
        var presentation = Activator.CreateInstance(hostType("ActrChildWindowPresentation"));
        using var session = (IDisposable)Activator.CreateInstance(hostType("ActrTabSession"),
            [presentation, package, "actr://test/guest", null, null, storage, null])!;
        tab.GetType().GetProperty("ActrContent")!.SetValue(tab, session);
        var documentId = storageType.GetProperty("DocumentId")!.GetValue(storage);
        var payload = JsonSerializer.SerializeToElement(new
            { documentId, operation = "setItem", inputJson = """{"key":"theme","value":"private"}""" });
        void Write() => storageType.GetMethod("Perform")!.Invoke(storage, [payload]);

        Write();
        var database = Path.Combine(profile, "actr", "guest-storage.db");
        await VerifyCloseWithPendingWriteAsync(form, database, Write);
    }

    private static async Task VerifyCloseWithPendingWriteAsync(Form form, string database, Action write)
    {
        using var connection = new SqliteConnection(new SqliteConnectionStringBuilder
            { DataSource = database, Pooling = false }.ToString());
        connection.Open();
        using var blocker = connection.BeginTransaction(deferred: false);
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var pending = Task.Run(() => { started.SetResult(); write(); });
        await started.Task.WaitAsync(TimeSpan.FromSeconds(2));
        await Task.Delay(50);
        if (pending.IsCompleted)
            throw new InvalidOperationException("The storage write did not wait for the SQLite transaction.");

        var releasing = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var release = Task.Run(async () =>
        {
            await Task.Delay(250);
            releasing.SetResult();
            blocker.Rollback();
            connection.Close();
        });
        form.Close();
        var closedBeforeWriteWasReleased = !releasing.Task.IsCompleted;
        release.GetAwaiter().GetResult();
        pending.GetAwaiter().GetResult();
        if (closedBeforeWriteWasReleased)
            throw new InvalidOperationException("The private window closed before its pending Guest storage write was released.");
        try
        {
            write();
        }
        catch (TargetInvocationException error) when (error.InnerException is ObjectDisposedException)
        {
            return;
        }
        throw new InvalidOperationException("The private window did not dispose its Guest storage before returning from Close().");
    }
}
