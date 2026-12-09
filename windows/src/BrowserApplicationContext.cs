using System.Windows.Forms;

namespace Actrium.Windows;

internal sealed class BrowserApplicationContext : ApplicationContext
{
    private int openWindowCount;

    public BrowserApplicationContext(WindowsStartupOptions startupOptions)
    {
        var isPrivateStartup = startupOptions.IsPrivate;
        OpenWindow(
            startupOptions,
            isPrivateStartup
                ? BrowserProfilePolicy.GetPrivateUserDataFolder(Guid.NewGuid())
                : BrowserProfilePolicy.GetDefaultUserDataFolder(),
            restoreSession: !isPrivateStartup,
            persistSession: !isPrivateStartup,
            restoreWindowState: !isPrivateStartup,
            persistWindowState: !isPrivateStartup,
            isPrivateWindow: isPrivateStartup);
    }

    private void OpenWindow(
        WindowsStartupOptions startupOptions,
        string userDataFolder,
        bool restoreSession,
        bool persistSession,
        bool restoreWindowState,
        bool persistWindowState,
        bool isPrivateWindow)
    {
        var window = new MainForm(
            startupOptions,
            BrowserSessionStore.CreateDefault(),
            BrowserWindowStateStore.CreateDefault(),
            userDataFolder,
            restoreSession,
            persistSession,
            restoreWindowState,
            persistWindowState,
            isPrivateWindow);
        window.NewWindowRequested += OnNewWindowRequested;
        window.NewPrivateWindowRequested += OnNewPrivateWindowRequested;
        window.FormClosed += OnWindowClosed;

        openWindowCount++;
        window.Show();
    }

    private void OnNewWindowRequested(object? sender, BrowserNewWindowRequestedEventArgs args)
    {
        OpenWindow(
            new WindowsStartupOptions(args.InitialUrl),
            BrowserProfilePolicy.GetDefaultUserDataFolder(),
            restoreSession: false,
            persistSession: false,
            restoreWindowState: false,
            persistWindowState: false,
            isPrivateWindow: false);
    }

    private void OnNewPrivateWindowRequested(object? sender, BrowserNewWindowRequestedEventArgs args)
    {
        OpenWindow(
            new WindowsStartupOptions(args.InitialUrl),
            BrowserProfilePolicy.GetPrivateUserDataFolder(Guid.NewGuid()),
            restoreSession: false,
            persistSession: false,
            restoreWindowState: false,
            persistWindowState: false,
            isPrivateWindow: true);
    }

    private async void OnWindowClosed(object? sender, FormClosedEventArgs args)
    {
        try
        {
            if (sender is MainForm window)
            {
                window.NewWindowRequested -= OnNewWindowRequested;
                window.NewPrivateWindowRequested -= OnNewPrivateWindowRequested;
                window.FormClosed -= OnWindowClosed;
                await window.DeletePrivateProfileAsync();
            }
        }
        finally
        {
            openWindowCount--;
            if (openWindowCount == 0)
                ExitThread();
        }
    }
}
