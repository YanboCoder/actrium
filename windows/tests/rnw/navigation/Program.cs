using System.Collections;
using System.Reflection;
using System.Text.Json;
using Microsoft.Web.WebView2.Core;
using Microsoft.Web.WebView2.WinForms;

internal static class Program
{
    private const BindingFlags PrivateInstance = BindingFlags.Instance | BindingFlags.NonPublic;

    [STAThread]
    private static int Main(string[] args)
    {
        var privateClose = args is ["--private-close"];
        if (!privateClose && args.Length != 3)
            throw new ArgumentException("Expected a trusted profile, a signed Guest and the portable Helper path.");
        var assembly = Assembly.Load("Actrium");
        var pathsType = assembly.GetType("Actrium.Windows.WindowsAppPaths", throwOnError: true)!;
        var profileVariable = (string)pathsType.GetField("UserDataRootEnvironmentVariable")!.GetRawConstantValue()!;
        if (privateClose)
            return PrivateWindowStorageProbe.Run(assembly, profileVariable);

        Environment.SetEnvironmentVariable(profileVariable, args[0]);
        Environment.SetEnvironmentVariable("ACTRIUM_WINDOWS_RNW_HELPER", args[2]);
        ApplicationConfiguration.Initialize();

        var optionsType = assembly.GetType("Actrium.Windows.WindowsStartupOptions", throwOnError: true)!;
        var firstPage = WritePage(args[0], "initial.html");
        var nextPage = WritePage(args[0], "next.html");
        var options = optionsType.GetMethod("FromArgs")!.Invoke(null, [new[] { "--url", firstPage }]);
        var formType = assembly.GetType("Actrium.Windows.MainForm", throwOnError: true)!;
        using var form = (Form)Activator.CreateInstance(formType, options)!;
        var result = 1;
        form.Shown += async (_, _) =>
        {
            try
            {
                await SelectedFileCapabilityProbe.RunAsync(form, args[0]);
                await VerifyNavigationAsync(form, new Uri(args[1]).AbsoluteUri, firstPage, nextPage);
                Console.WriteLine("[ok] Guest keeps the same active tab and address while the old WebView attempts navigation or opens a popup");
                result = 0;
            }
            catch (Exception error)
            {
                Console.Error.WriteLine(error);
            }
            finally
            {
                form.Close();
            }
        };
        Application.Run(form);
        return result;
    }

    private static async Task VerifyNavigationAsync(Form form, string guest, string firstPage, string nextPage)
    {
        var formType = form.GetType();
        var activeTab = formType.GetField("activeTab", PrivateInstance)!;
        var toolbar = formType.GetField("toolbar", PrivateInstance)!.GetValue(form)!;
        var addressBox = (TextBox)toolbar.GetType().GetField("addressBox", PrivateInstance)!.GetValue(toolbar)!;
        var submitAddress = toolbar.GetType().GetMethod("SubmitAddress", PrivateInstance)!;
        void Navigate(string address)
        {
            addressBox.Text = address;
            submitAddress.Invoke(toolbar, null);
        }

        WebView2? webView = null;
        await WaitForAsync(() =>
        {
            webView = Value(activeTab.GetValue(form), "WebView") as WebView2;
            return webView?.Source?.AbsoluteUri == firstPage;
        }, "The initial web page did not open.");
        var tab = activeTab.GetValue(form)!;
        var browser = webView!.CoreWebView2;
        Navigate(guest);
        await WaitForAsync(() => Value(tab, "ActrContent") is not null || Value(tab, "ActrOpenError") is not null,
            "The signed Guest did not take over the tab.");
        if (Value(tab, "ActrOpenError") is string guestError)
            throw new InvalidOperationException($"The signed Guest failed to open: {guestError}.");

        await VerifyBlockedPopupAsync(form, browser, nextPage);

        var intercepted = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        void CaptureNavigation(object? sender, CoreWebView2NavigationStartingEventArgs args)
        {
            if (args.Uri == nextPage)
                intercepted.TrySetResult(args.Cancel);
        }
        browser.NavigationStarting += CaptureNavigation;
        try
        {
            browser.Navigate(nextPage);
            if (!await intercepted.Task.WaitAsync(TimeSpan.FromSeconds(10)))
                throw new InvalidOperationException("The old WebView was allowed to navigate while the Guest was active.");
        }
        finally
        {
            browser.NavigationStarting -= CaptureNavigation;
        }
        if (!ReferenceEquals(tab, activeTab.GetValue(form)) || (string?)Value(tab, "Address") != guest || addressBox.Text != guest)
            throw new InvalidOperationException("The Guest tab lost its address.");
        VerifySavedGuestAddress(form, guest);

        Navigate(nextPage);
        await WaitForAsync(() => Value(tab, "ActrContent") is null && browser.Source == nextPage,
            "Explicit navigation did not switch the same tab back to web content.");
    }

    private static async Task VerifyBlockedPopupAsync(Form form, CoreWebView2 browser, string address)
    {
        var tabs = (ICollection)form.GetType().GetField("tabs", PrivateInstance)!.GetValue(form)!;
        var initialCount = tabs.Count;
        var intercepted = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        void CapturePopup(object? sender, CoreWebView2NewWindowRequestedEventArgs args)
        {
            if (args.Uri == address)
                intercepted.TrySetResult(args.Handled);
        }

        browser.NewWindowRequested += CapturePopup;
        try
        {
            await browser.ExecuteScriptAsync($"void window.open({JsonSerializer.Serialize(address)}, '_blank')")
                .WaitAsync(TimeSpan.FromSeconds(10));
            if (!await intercepted.Task.WaitAsync(TimeSpan.FromSeconds(10)) || tabs.Count != initialCount)
                throw new InvalidOperationException("The old WebView was allowed to open a tab while the Guest was active.");
        }
        finally
        {
            browser.NewWindowRequested -= CapturePopup;
        }
    }

    private static void VerifySavedGuestAddress(Form form, string guest)
    {
        var formType = form.GetType();
        formType.GetMethod("PersistSession", PrivateInstance)!.Invoke(form, null);
        var sessionStore = formType.GetField("sessionStore", PrivateInstance)!.GetValue(form)!;
        var snapshot = sessionStore.GetType().GetMethod("Load")!.Invoke(sessionStore, null);
        var savedTabs = ((IEnumerable)Value(snapshot, "Tabs")!).Cast<object>();
        if ((string?)Value(savedTabs.Single(), "Address") != guest)
            throw new InvalidOperationException("The browser session did not save the Guest address.");
    }

    private static object? Value(object? owner, string name) => owner?.GetType().GetProperty(name)!.GetValue(owner);

    private static string WritePage(string profile, string fileName)
    {
        var path = Path.Combine(profile, fileName);
        File.WriteAllText(path, $"<!doctype html><title>{fileName}</title>");
        return new Uri(path).AbsoluteUri;
    }

    private static async Task WaitForAsync(Func<bool> ready, string error)
    {
        using var deadline = new CancellationTokenSource(TimeSpan.FromSeconds(40));
        try
        {
            while (!ready())
                await Task.Delay(100, deadline.Token);
        }
        catch (OperationCanceledException) when (deadline.IsCancellationRequested)
        {
            throw new TimeoutException(error);
        }
    }
}
