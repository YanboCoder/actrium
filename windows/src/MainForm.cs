using System.ComponentModel;
using System.Diagnostics;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Windows.Forms;
using Microsoft.Data.Sqlite;
using Microsoft.Web.WebView2.Core;
using Microsoft.Web.WebView2.WinForms;

namespace Actrium.Windows;

internal sealed partial class MainForm : Form
{
    private readonly WindowsStartupOptions startupOptions;
    private readonly BrowserSessionStore sessionStore;
    private readonly BrowserHistoryStore historyStore;
    private readonly BrowserBookmarkStore bookmarkStore;
    private readonly BrowserSearchSettingsStore searchSettingsStore;
    private readonly BrowserStartupSettingsStore startupSettingsStore;
    private readonly BrowserWindowStateStore windowStateStore;
    private readonly string userDataFolder;
    private readonly bool shouldRestoreSession;
    private readonly bool shouldPersistSession;
    private readonly bool shouldRestoreWindowState;
    private readonly bool shouldPersistWindowState;
    private readonly bool isPrivateWindow;
    private readonly BrowserAppMenu appMenu;
    private readonly Panel contentHost;
    private readonly BrowserToolbar toolbar;
    private readonly BrowserFindBar findBar;
    private readonly BrowserDownloadManager downloadManager;
    private readonly BrowserPermissionManager permissionManager;
    private readonly BrowserScriptDialogManager scriptDialogManager;
    private readonly BrowserExternalProtocolManager externalProtocolManager;
    private readonly BrowserContentBlockingStore contentBlockingStore;
    private readonly BrowserStorageSyncCredentialStore browserSyncCredentialStore;
    private readonly BrowserSyncProviderSettingsStore browserSyncProviderSettingsStore;
    private readonly BrowserStorageSyncCoordinator browserSyncCoordinator;
    private readonly BrowserStorageSyncScheduler browserSyncScheduler;
    private readonly Panel webViewHost;
    private readonly BrowserStartPage startPage;
    private readonly BrowserTabOverviewPanel overviewPanel;
    private readonly BrowserStatusOverlay statusOverlay;
    private readonly List<BrowserTab> tabs = [];
    private readonly BrowserClosedTabStack closedTabs = new();
    private CoreWebView2Environment? webViewEnvironment;
    private TaskCompletionSource? privateBrowserExited;
    private BrowserTab? activeTab;
    private BrowserBookmarkSnapshot bookmarkSnapshot = BrowserBookmarkSnapshot.Empty();
    private BrowserSearchSettingsSnapshot searchSettingsSnapshot = BrowserSearchSettingsSnapshot.Default();
    private BrowserStartupSettingsSnapshot startupSettingsSnapshot = BrowserStartupSettingsSnapshot.Default();
    private FormBorderStyle windowedFormBorderStyle;
    private FormWindowState windowedWindowState;
    private bool windowedTopMost;
    private bool windowedToolbarVisible;
    private bool windowedFindBarVisible;
    private bool isFullScreen;
    private bool isBrowserFullScreen;
    private bool isPageFullScreen;
    private bool startupFailed;
    private bool contentBlockingEnabled;
    private string lastFindQuery = string.Empty;
    private string? lastCompletedDownloadPath;

    public MainForm(WindowsStartupOptions startupOptions)
        : this(
            startupOptions,
            BrowserSessionStore.CreateDefault(),
            BrowserWindowStateStore.CreateDefault())
    {
    }

    internal MainForm(WindowsStartupOptions startupOptions, BrowserSessionStore sessionStore)
        : this(startupOptions, sessionStore, BrowserWindowStateStore.CreateDefault())
    {
    }

    internal MainForm(
        WindowsStartupOptions startupOptions,
        BrowserSessionStore sessionStore,
        BrowserWindowStateStore windowStateStore)
        : this(
            startupOptions,
            sessionStore,
            windowStateStore,
            BrowserProfilePolicy.GetDefaultUserDataFolder(),
            restoreSession: true,
            persistSession: true,
            restoreWindowState: true,
            persistWindowState: true,
            isPrivateWindow: false)
    {
    }

    internal MainForm(
        WindowsStartupOptions startupOptions,
        BrowserSessionStore sessionStore,
        BrowserWindowStateStore windowStateStore,
        string userDataFolder,
        bool restoreSession,
        bool persistSession,
        bool restoreWindowState,
        bool persistWindowState,
        bool isPrivateWindow)
    {
        this.startupOptions = startupOptions;
        this.sessionStore = sessionStore;
        historyStore = BrowserHistoryStore.CreateDefault();
        bookmarkStore = BrowserBookmarkStore.CreateDefault();
        bookmarkSnapshot = bookmarkStore.Load();
        searchSettingsStore = BrowserSearchSettingsStore.CreateDefault();
        searchSettingsSnapshot = searchSettingsStore.Load();
        startupSettingsStore = BrowserStartupSettingsStore.CreateDefault();
        startupSettingsSnapshot = startupSettingsStore.Load();
        this.windowStateStore = windowStateStore;
        this.userDataFolder = userDataFolder;
        shouldRestoreSession = restoreSession;
        shouldPersistSession = persistSession;
        shouldRestoreWindowState = restoreWindowState;
        shouldPersistWindowState = persistWindowState;
        this.isPrivateWindow = isPrivateWindow;
        contentBlockingStore = BrowserContentBlockingStore.CreateDefault();
        contentBlockingEnabled = contentBlockingStore.Load().IsEnabled;
        browserSyncCredentialStore = BrowserStorageSyncCredentialStore.CreateDefault();
        // Provider settings sit alongside the endpoint credential store: a
        // configured cloud provider connection routes browser sync through
        // the provider branch; the endpoint credentials stay the
        // development-only reference path.
        browserSyncProviderSettingsStore =
            BrowserSyncProviderSettingsStore.CreateDefault();
        // The coordinator stays reachable next to its scheduler: the sync
        // settings dialog reads the last provider round's diagnostics
        // summary from it for the collapsible diagnostics detail.
        browserSyncCoordinator = BrowserStorageSyncCoordinator.CreateDefault(
            browserSyncCredentialStore,
            browserSyncProviderSettingsStore);
        browserSyncScheduler = new BrowserStorageSyncScheduler(browserSyncCoordinator);
        Text = GetProductWindowTitle();
        Width = 1280;
        Height = 800;
        MinimumSize = new Size(960, 640);

        appMenu = new BrowserAppMenu();
        toolbar = new BrowserToolbar();
        findBar = new BrowserFindBar();
        downloadManager = new BrowserDownloadManager(this, ShowTransientStatus, SetLastCompletedDownload);
        permissionManager = new BrowserPermissionManager(this, ShowTransientStatus);
        scriptDialogManager = new BrowserScriptDialogManager(this);
        externalProtocolManager = new BrowserExternalProtocolManager(this, ShowTransientStatus);
        webViewHost = new Panel
        {
            Dock = DockStyle.Fill,
        };
        startPage = new BrowserStartPage();
        startPage.Navigate += OpenStartPageAddress;
        webViewHost.Controls.Add(startPage);
        contentHost = new Panel { Dock = DockStyle.Fill };
        contentHost.Controls.Add(webViewHost);
        // Tab overview surface (macOS Overview canvas): a card grid that
        // overlays the content host as a sibling of the docked webViewHost.
        // ShowTabOverview raises it above the WebView2 child HWND — both
        // are HWND-backed, so WinForms child z-order applies.
        overviewPanel = new BrowserTabOverviewPanel();
        contentHost.Controls.Add(overviewPanel);
        // Bottom-left status bubble above the content host (Chrome
        // behavior); it replaced the fixed toolbar status column. A sibling
        // of the docked webViewHost, kept on top by z-order.
        statusOverlay = new BrowserStatusOverlay();
        contentHost.Controls.Add(statusOverlay);
        statusOverlay.BringToFront();

        Controls.Add(contentHost);
        Controls.Add(findBar);
        Controls.Add(toolbar);
        // Compact app menu: every menu click funnels into the single
        // command router shared with keyboard shortcut handling.
        appMenu.CommandRequested += (_, args) => ExecuteCommand(args.Command, args.Argument);
        appMenu.SetSearchEngine(searchSettingsSnapshot.SearchEngineId);
        appMenu.SetRestorePreviousSession(startupSettingsSnapshot.RestorePreviousSession);
        appMenu.SetContentBlockingEnabled(contentBlockingEnabled);
        WireTabStrip();
        WireOverview();
        WireToolbar();
        WireFindBar();

        // Theme lifecycle: subscribe per form and unsubscribe on FormClosed so
        // closed windows are not kept alive by the singleton manager across
        // the multi-window application lifetime. A DPI change re-runs the
        // cascade because every ApplyTheme re-measures from DeviceDpi.
        BrowserThemeManager.Instance.Changed += OnSystemThemeChanged;
        FormClosed += OnFormClosedUnsubscribeTheme;
        // The app menu is a component, not a child control, so the form
        // does not dispose it implicitly.
        FormClosed += (_, _) => appMenu.Dispose();
        DpiChanged += (_, _) => ApplyTheme(BrowserThemeManager.Instance.Current);
        ApplyTheme(BrowserThemeManager.Instance.Current);

        Load += OnLoad;
        FormClosing += OnFormClosing;
    }

    public event EventHandler<BrowserNewWindowRequestedEventArgs>? NewWindowRequested;
    public event EventHandler<BrowserNewWindowRequestedEventArgs>? NewPrivateWindowRequested;

    private async void OnLoad(object? sender, EventArgs args)
    {
        try
        {
            RestoreWindowState();
            await RestoreInitialTabsAsync();
        }
        catch (Exception error)
        {
            ShowStartupError(error);
        }
    }

    private const int WM_SETTINGCHANGE = 0x001A;
    private const int DWMWA_USE_IMMERSIVE_DARK_MODE = 20;
    private const int DWMWA_USE_IMMERSIVE_DARK_MODE_BEFORE_20H1 = 19;

    [DllImport("dwmapi.dll", ExactSpelling = true)]
    private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attribute, ref int value, int size);

    protected override void WndProc(ref Message message)
    {
        // The system broadcasts WM_SETTINGCHANGE with "ImmersiveColorSet"
        // when the light/dark app mode flips. The manager compares before
        // raising, so N open windows receiving the broadcast still produce
        // a single theme cascade.
        if (message.Msg == WM_SETTINGCHANGE
            && string.Equals(
                Marshal.PtrToStringUni(message.LParam),
                "ImmersiveColorSet",
                StringComparison.OrdinalIgnoreCase))
        {
            BrowserThemeManager.Instance.RefreshFromSystem();
        }

        base.WndProc(ref message);
    }

    protected override void OnHandleCreated(EventArgs args)
    {
        base.OnHandleCreated(args);
        ApplyImmersiveTitleBar(BrowserThemeManager.Instance.Current.IsDark);
    }

    private void OnSystemThemeChanged(object? sender, EventArgs args)
    {
        ApplyTheme(BrowserThemeManager.Instance.Current);
    }

    private void OnFormClosedUnsubscribeTheme(object? sender, FormClosedEventArgs args)
    {
        BrowserThemeManager.Instance.Changed -= OnSystemThemeChanged;
    }

    /// <summary>
    /// Cascades the shared theme through the whole chrome stack, the caption
    /// bar and every tab's WebView2 profile (private-window profiles
    /// included). Runs at construction, on system theme change and on DPI
    /// change; consumers re-measure their metrics from DeviceDpi.
    /// </summary>
    private void ApplyTheme(BrowserTheme theme)
    {
        BackColor = theme.WindowBackground;
        webViewHost.BackColor = theme.WindowBackground;
        // Global renderer so menu drop-downs (which do not inherit a parent
        // strip's renderer) follow the palette as well.
        ToolStripManager.Renderer = new BrowserToolStripRenderer(theme);
        appMenu.ApplyTheme(theme);
        contentHost.BackColor = theme.WindowBackground;
        toolbar.ApplyTheme(theme);
        findBar.ApplyTheme(theme);
        startPage.ApplyTheme(theme);
        overviewPanel.ApplyTheme(theme);
        statusOverlay.ApplyTheme(theme);
        ApplyImmersiveTitleBar(theme.IsDark);
        foreach (var tab in tabs)
        {
            ApplyWebViewColorScheme(tab, theme);
        }
    }

    /// <summary>Dark caption bar: attribute 20, with the pre-20H1 fallback 19.</summary>
    private void ApplyImmersiveTitleBar(bool isDark)
    {
        if (!IsHandleCreated)
        {
            return;
        }

        var value = isDark ? 1 : 0;
        if (DwmSetWindowAttribute(Handle, DWMWA_USE_IMMERSIVE_DARK_MODE, ref value, sizeof(int)) != 0)
        {
            _ = DwmSetWindowAttribute(Handle, DWMWA_USE_IMMERSIVE_DARK_MODE_BEFORE_20H1, ref value, sizeof(int));
        }
    }

    private static void ApplyWebViewColorScheme(BrowserTab tab, BrowserTheme theme)
    {
        if (tab.WebView.CoreWebView2 is CoreWebView2 coreWebView)
        {
            coreWebView.Profile.PreferredColorScheme = theme.IsDark
                ? CoreWebView2PreferredColorScheme.Dark
                : CoreWebView2PreferredColorScheme.Light;
        }
    }

    private void OnFormClosing(object? sender, FormClosingEventArgs args)
    {
        if (shouldPersistWindowState && !startupFailed)
        {
            PersistWindowState();
        }

        if (shouldPersistSession && !startupFailed)
        {
            PersistSession();
        }

        if (isPrivateWindow && privateBrowserExited is null && webViewEnvironment is { } environment)
        {
            // The last WebView may release the profile as soon as it is disposed.
            privateBrowserExited = new(TaskCreationOptions.RunContinuationsAsynchronously);
            environment.BrowserProcessExited += OnPrivateBrowserExited;
        }

        var closingTabs = tabs.ToArray();
        tabs.Clear();
        activeTab = null;
        foreach (var session in startingActrSessions.ToArray())
            session.Dispose();
        foreach (var tab in closingTabs)
            tab.Dispose();

        browserSyncScheduler.Dispose();
    }

    private void OnPrivateBrowserExited(object? sender, CoreWebView2BrowserProcessExitedEventArgs args) =>
        privateBrowserExited?.TrySetResult();

    internal async Task DeletePrivateProfileAsync()
    {
        if (!isPrivateWindow)
            return;

        try
        {
            if (BrowserProfilePolicy.TryDeleteUserDataFolder(userDataFolder) || !Directory.Exists(userDataFolder))
                return;

            if (privateBrowserExited is { } exited)
                await Task.WhenAny(exited.Task, Task.Delay(TimeSpan.FromSeconds(5)));

            if (!BrowserProfilePolicy.TryDeleteUserDataFolder(userDataFolder) && Directory.Exists(userDataFolder))
                Trace.TraceWarning("Could not remove the private browser profile after closing the window.");
        }
        finally
        {
            if (privateBrowserExited is not null && webViewEnvironment is { } environment)
                environment.BrowserProcessExited -= OnPrivateBrowserExited;
        }
    }

    private static void ConfigureWebView(CoreWebView2 coreWebView)
    {
        coreWebView.Settings.AreDefaultContextMenusEnabled = true;
        coreWebView.Settings.AreDefaultScriptDialogsEnabled = false;
        coreWebView.Settings.AreDevToolsEnabled = true;
        coreWebView.Settings.IsStatusBarEnabled = false;
        coreWebView.Settings.IsZoomControlEnabled = true;
    }

    private void WireTabStrip()
    {
        toolbar.TabStrip.TabSelected += (_, args) => SelectTabFromStrip(args.TabId);
        toolbar.TabStrip.TabCloseRequested += async (_, args) => await CloseTabAsync(args.TabId);
        toolbar.TabStrip.OtherTabsCloseRequested += async (_, args) => await CloseOtherTabsAsync(args.TabId);
        toolbar.TabStrip.TabMoveRequested += (_, args) => MoveTab(args.TabId, args.Index);
    }

    private void SelectTabFromStrip(Guid id)
    {
        ActivateTab(id);
        if (overviewPanel.Visible)
            HideTabOverview();
        else
            FocusActiveContent();
    }

    private void WireOverview()
    {
        // Click-to-focus dismisses the overview; closing a card keeps it
        // open (the SyncTabStrip cascade refreshes the remaining grid).
        overviewPanel.TabSelected += (_, args) =>
        {
            ActivateTab(args.TabId);
            HideTabOverview();
        };
        overviewPanel.TabCloseRequested += async (_, args) => await CloseTabAsync(args.TabId);
        overviewPanel.NewTabRequested += (_, _) => RequestNewTab();
    }

    private void MoveTab(Guid id, int index)
    {
        var source = tabs.FindIndex(tab => tab.Id == id);
        if (source < 0 || source == index || index < 0 || index >= tabs.Count)
            return;
        var tab = tabs[source];
        tabs.RemoveAt(source);
        tabs.Insert(index, tab);
        SyncTabStrip();
        if (tab == activeTab)
            toolbar.TabStrip.RevealActiveTab();
    }

    private async Task CloseOtherTabsAsync(Guid id)
    {
        if (!tabs.Any(tab => tab.Id == id))
            return;
        SelectTabFromStrip(id);
        foreach (var otherId in tabs.Where(tab => tab.Id != id).Select(tab => tab.Id).ToArray())
            await CloseTabAsync(otherId);
    }

    private void WireToolbar()
    {
        // Every toolbar button routes through the single command router,
        // except the reload/stop pair: its state-dependent flip already
        // lives in ReloadOrStopActiveTab, shared with the menu commands.
        // There is no Home button (Chrome default); home stays a menu
        // command plus Alt+Home.
        toolbar.NewTabRequested += (_, _) => ExecuteCommand(BrowserMenuCommand.NewTab);
        toolbar.OverviewToggleRequested += (_, _) => ExecuteCommand(BrowserMenuCommand.ToggleTabOverview);
        toolbar.CloseActiveTabRequested += (_, _) => ExecuteCommand(BrowserMenuCommand.CloseTab);
        toolbar.BackRequested += (_, _) => ExecuteCommand(BrowserMenuCommand.Back);
        toolbar.ForwardRequested += (_, _) => ExecuteCommand(BrowserMenuCommand.Forward);
        toolbar.ReloadRequested += (_, _) => ReloadOrStopActiveTab();
        toolbar.BookmarkRequested += (_, _) => ExecuteCommand(BrowserMenuCommand.BookmarkPage);
        toolbar.MenuRequested += (_, _) => ShowAppMenu();
        toolbar.AddressRequested += (_, args) => NavigateAddress(args.Address);
    }

    private void ShowAppMenu()
    {
        toolbar.ShowAppMenu(appMenu);
    }

    /// <summary>
    /// Single command router: every compact-menu click and every keyboard
    /// shortcut lands here, so command behavior cannot fork between input
    /// paths. The argument channel carries per-item data that a bare enum
    /// cannot express — currently the search engine id.
    /// </summary>
    private void ExecuteCommand(BrowserMenuCommand command, string? argument = null)
    {
        if (activeTab?.ActrContent is not null)
        {
            if (command is BrowserMenuCommand.Back or BrowserMenuCommand.Forward or BrowserMenuCommand.Find
                or BrowserMenuCommand.FindNext or BrowserMenuCommand.FindPrevious or BrowserMenuCommand.Print
                or BrowserMenuCommand.SavePdf or BrowserMenuCommand.DevTools or BrowserMenuCommand.ZoomIn
                or BrowserMenuCommand.ZoomOut or BrowserMenuCommand.ZoomReset)
                return;
        }
        switch (command)
        {
            case BrowserMenuCommand.NewTab:
                RequestNewTab();
                break;
            case BrowserMenuCommand.NewWindow:
                RequestNewWindow();
                break;
            case BrowserMenuCommand.NewPrivateWindow:
                RequestNewPrivateWindow();
                break;
            case BrowserMenuCommand.CloseTab:
                RequestCloseActiveTab();
                break;
            case BrowserMenuCommand.ReopenClosedTab:
                ReopenClosedTab();
                break;
            case BrowserMenuCommand.DuplicateTab:
                DuplicateActiveTab();
                break;
            case BrowserMenuCommand.OpenFile:
                OpenLocalFile();
                break;
            case BrowserMenuCommand.CopyAddress:
                CopyActivePageAddress();
                break;
            case BrowserMenuCommand.OpenInDefaultBrowser:
                OpenActivePageInDefaultBrowser();
                break;
            case BrowserMenuCommand.SavePdf:
                _ = SaveActiveTabAsPdfAsync();
                break;
            case BrowserMenuCommand.Print:
                PrintActiveTab();
                break;
            case BrowserMenuCommand.Exit:
                Close();
                break;
            case BrowserMenuCommand.Back:
                NavigateBack();
                break;
            case BrowserMenuCommand.Forward:
                NavigateForward();
                break;
            case BrowserMenuCommand.Home:
                NavigateHomeDocument();
                break;
            case BrowserMenuCommand.ShowHistory:
                _ = OpenLibraryTabAsync(NavigationPolicy.HistoryAddress);
                break;
            case BrowserMenuCommand.BookmarkPage:
                ToggleActivePageBookmark();
                break;
            case BrowserMenuCommand.ShowBookmarks:
                _ = OpenLibraryTabAsync(NavigationPolicy.BookmarksAddress);
                break;
            case BrowserMenuCommand.Reload:
                ReloadActiveTab();
                break;
            case BrowserMenuCommand.Stop:
                StopLoadingActiveTab();
                break;
            case BrowserMenuCommand.ZoomIn:
                ZoomInActiveTab();
                break;
            case BrowserMenuCommand.ZoomOut:
                ZoomOutActiveTab();
                break;
            case BrowserMenuCommand.ZoomReset:
                ResetActiveTabZoom();
                break;
            case BrowserMenuCommand.FullScreen:
                ToggleBrowserFullScreen();
                break;
            case BrowserMenuCommand.ToggleTabOverview:
                ToggleTabOverview();
                break;
            case BrowserMenuCommand.Find:
                OpenFindBar();
                break;
            case BrowserMenuCommand.FindNext:
                RepeatFind(forward: true);
                break;
            case BrowserMenuCommand.FindPrevious:
                RepeatFind(forward: false);
                break;
            case BrowserMenuCommand.FocusAddress:
                toolbar.FocusAddress();
                break;
            case BrowserMenuCommand.DevTools:
                OpenDeveloperTools();
                break;
            case BrowserMenuCommand.OpenDownloadsFolder:
                OpenDownloadsFolder();
                break;
            case BrowserMenuCommand.OpenLastDownload:
                OpenLastDownload();
                break;
            case BrowserMenuCommand.RevealLastDownload:
                RevealLastDownloadInFolder();
                break;
            case BrowserMenuCommand.SelectSearchEngine:
                if (!string.IsNullOrWhiteSpace(argument))
                {
                    SetSearchEngine(argument);
                }

                break;
            case BrowserMenuCommand.RestoreSessionToggle:
                SetRestorePreviousSession(!startupSettingsSnapshot.RestorePreviousSession);
                break;
            case BrowserMenuCommand.BlockAdsToggle:
                ToggleContentBlocking();
                break;
            case BrowserMenuCommand.ConfigureSync:
                ConfigureBrowserSyncConnection();
                break;
            case BrowserMenuCommand.SyncNow:
                _ = SyncBrowserDataNowAsync();
                break;
            case BrowserMenuCommand.SyncStatus:
                ShowBrowserSyncStatus();
                break;
            case BrowserMenuCommand.ClearBrowsingData:
                _ = ClearBrowsingDataAsync();
                break;
        }
    }

    private void WireFindBar()
    {
        findBar.FindRequested += async (_, args) => await FindInActiveTabAsync(args.Query, args.Forward);
        findBar.CloseRequested += (_, _) => CloseFindBar();
    }

    /// <summary>
    /// Sole owner of keyboard command handling: primaries and aliases from
    /// the menu model route into ExecuteCommand (the app menu never
    /// registers ShortcutKeys, so key handling cannot fork between the menu
    /// and this method), Escape resolves through BrowserEscapePolicy, and
    /// Alt+E/Alt+F/F10 open the compact app menu (Chrome/Edge convention).
    /// </summary>
    protected override bool ProcessCmdKey(ref Message message, Keys keyData)
    {
        if (TryHandleAppShortcut(keyData))
        {
            return true;
        }

        return base.ProcessCmdKey(ref message, keyData);
    }

    /// <summary>
    /// Shared shortcut routing for both entry points: ProcessCmdKey (keys
    /// while WinForms controls own focus) and the per-tab WebView KeyDown
    /// relay (accelerator keys while the page owns focus). Returns true
    /// when the key mapped to a command.
    /// </summary>
    private bool TryHandleAppShortcut(Keys keyData)
    {
        if (TryHandleTabShortcut(keyData))
        {
            return true;
        }

        switch (keyData)
        {
            case Keys.Alt | Keys.E:
            case Keys.Alt | Keys.F:
            case Keys.F10:
                ShowAppMenu();
                return true;
            case Keys.Control | Keys.L:
                ExecuteCommand(BrowserMenuCommand.FocusAddress);
                return true;
            case Keys.Control | Keys.T:
                ExecuteCommand(BrowserMenuCommand.NewTab);
                return true;
            case Keys.Control | Keys.N:
                ExecuteCommand(BrowserMenuCommand.NewWindow);
                return true;
            case Keys.Control | Keys.Shift | Keys.N:
                ExecuteCommand(BrowserMenuCommand.NewPrivateWindow);
                return true;
            case Keys.Control | Keys.W:
                ExecuteCommand(BrowserMenuCommand.CloseTab);
                return true;
            case Keys.Control | Keys.Shift | Keys.T:
                ExecuteCommand(BrowserMenuCommand.ReopenClosedTab);
                return true;
            case Keys.Control | Keys.F:
                ExecuteCommand(BrowserMenuCommand.Find);
                return true;
            case Keys.F3:
                ExecuteCommand(BrowserMenuCommand.FindNext);
                return true;
            case Keys.Shift | Keys.F3:
                ExecuteCommand(BrowserMenuCommand.FindPrevious);
                return true;
            case Keys.Control | Keys.O:
                ExecuteCommand(BrowserMenuCommand.OpenFile);
                return true;
            case Keys.Control | Keys.P:
                ExecuteCommand(BrowserMenuCommand.Print);
                return true;
            case Keys.Control | Keys.S:
                ExecuteCommand(BrowserMenuCommand.SavePdf);
                return true;
            case Keys.Control | Keys.R:
            case Keys.F5:
                ExecuteCommand(BrowserMenuCommand.Reload);
                return true;
            case Keys.Escape:
                // Escape always dismisses the status overlay (pinned
                // statuses persist until Escape, click or navigation) and
                // then still resolves through the escape policy.
                statusOverlay.HideStatus();
                switch (BrowserEscapePolicy.Resolve(
                    overviewPanel.Visible,
                    findBar.Visible,
                    isPageFullScreen,
                    isBrowserFullScreen,
                    activeTab?.IsNavigating == true))
                {
                    case BrowserEscapeAction.DismissOverview:
                        HideTabOverview();
                        break;
                    case BrowserEscapeAction.CloseFindBar:
                        CloseFindBar();
                        break;
                    case BrowserEscapeAction.ExitFullScreen:
                        RequestExitFullScreen();
                        break;
                    case BrowserEscapeAction.Stop:
                        ExecuteCommand(BrowserMenuCommand.Stop);
                        break;
                }

                return true;
            case Keys.Control | Keys.Oemplus:
            case Keys.Control | Keys.Shift | Keys.Oemplus:
            case Keys.Control | Keys.Add:
                ExecuteCommand(BrowserMenuCommand.ZoomIn);
                return true;
            case Keys.Control | Keys.OemMinus:
            case Keys.Control | Keys.Subtract:
                ExecuteCommand(BrowserMenuCommand.ZoomOut);
                return true;
            case Keys.Control | Keys.D0:
            case Keys.Control | Keys.NumPad0:
                ExecuteCommand(BrowserMenuCommand.ZoomReset);
                return true;
            case Keys.Alt | Keys.Left:
                ExecuteCommand(BrowserMenuCommand.Back);
                return true;
            case Keys.Alt | Keys.Right:
                ExecuteCommand(BrowserMenuCommand.Forward);
                return true;
            case Keys.Alt | Keys.Home:
                ExecuteCommand(BrowserMenuCommand.Home);
                return true;
            case Keys.Control | Keys.H:
                ExecuteCommand(BrowserMenuCommand.ShowHistory);
                return true;
            case Keys.Control | Keys.D:
                ExecuteCommand(BrowserMenuCommand.BookmarkPage);
                return true;
            case Keys.Control | Keys.Shift | Keys.O:
                ExecuteCommand(BrowserMenuCommand.ShowBookmarks);
                return true;
            case Keys.F11:
                ExecuteCommand(BrowserMenuCommand.FullScreen);
                return true;
            case Keys.Control | Keys.Shift | Keys.A:
                ExecuteCommand(BrowserMenuCommand.ToggleTabOverview);
                return true;
            case Keys.Control | Keys.Shift | Keys.I:
                ExecuteCommand(BrowserMenuCommand.DevTools);
                return true;
            case Keys.Control | Keys.J:
                ExecuteCommand(BrowserMenuCommand.OpenDownloadsFolder);
                return true;
            case Keys.Control | Keys.Shift | Keys.Delete:
                ExecuteCommand(BrowserMenuCommand.ClearBrowsingData);
                return true;
        }

        return false;
    }

    private void WireWebViewEvents(BrowserTab tab, CoreWebView2 coreWebView)
    {
        // The WinForms WebView2 wrapper re-surfaces browser accelerator
        // keys (Ctrl/Alt combos, function keys) as KeyDown while the page
        // owns focus; regular typing never reaches this handler. Routing
        // them through TryHandleAppShortcut keeps shortcuts working after
        // focus moves into page content. Escape stays visible to the page
        // (sites dismiss their own UI with it); other handled accelerators
        // are consumed so the browser default cannot fire twice.
        tab.WebView.KeyDown += (_, e) =>
        {
            if (TryHandleAppShortcut(e.KeyData) && e.KeyData != Keys.Escape)
            {
                e.Handled = true;
                e.SuppressKeyPress = true;
            }
        };

        coreWebView.AddWebResourceRequestedFilter(
            "*",
            CoreWebView2WebResourceContext.All,
            CoreWebView2WebResourceRequestSourceKinds.Document);
        coreWebView.WebResourceRequested += (_, args) =>
            HandleWebResourceRequested(coreWebView, args);

        coreWebView.NavigationStarting += (_, args) =>
            HandleNavigationStarting(tab, args);

        coreWebView.NavigationCompleted += (_, args) =>
        {
            if (tab.IsShowingStartPage || tab.ActrContent is not null || tab.PendingRealmAddress is not null
                || args.NavigationId != tab.WebNavigationId)
                return;
            tab.IsLoading = false;
            if (!args.IsSuccess)
            {
                var errorStatus = args.WebErrorStatus.ToString();
                if (!BrowserNavigationErrorPolicy.ShouldShowErrorDocument(errorStatus))
                {
                    // Superseded or stopped navigation: keep the current
                    // document (Chrome behavior); an error page here would
                    // clobber the newer navigation already in flight.
                    SyncActiveTabUi();
                    SyncTabStrip();
                    return;
                }

                ShowNavigationError(tab, errorStatus);
                return;
            }

            SyncActiveTabUi();
            SyncTabStrip();
            if (!tab.IsShowingErrorPage)
                RecordHistoryVisit(tab);
        };

        coreWebView.HistoryChanged += (_, _) =>
            SyncActiveTabUi();

        coreWebView.DownloadStarting += (_, args) =>
            downloadManager.HandleDownloadStarting(args);

        coreWebView.PermissionRequested += (_, args) =>
            permissionManager.HandlePermissionRequested(args);

        coreWebView.ScriptDialogOpening += (_, args) =>
        {
            var navigationId = tab.WebNavigationId;
            scriptDialogManager.Handle(args, () => !Disposing && !IsDisposed
                && activeTab == tab && tab.ActrContent is null && tab.WebNavigationId == navigationId);
        };

        coreWebView.ContainsFullScreenElementChanged += (_, _) =>
            SyncFullScreenState(tab);

        coreWebView.NewWindowRequested += (_, args) =>
        {
            args.Handled = true;
            if (tab.IsShowingStartPage || tab.ActrContent is not null)
                return;

            _ = OpenNewWindowRequestAsync(args.Uri);
        };

        coreWebView.SourceChanged += (_, _) =>
        {
            if (tab.IsShowingStartPage || tab.ActrContent is not null || tab.PendingRealmAddress is not null)
                return;
            if (!string.IsNullOrWhiteSpace(coreWebView.Source)
                && !NavigationPolicy.IsGeneratedDocumentUri(coreWebView.Source))
            {
                tab.Address = coreWebView.Source;
            }

            SyncActiveTabUi();
        };

        coreWebView.StatusBarTextChanged += (_, _) =>
            SyncStatusBarText(tab);

        coreWebView.FaviconChanged += async (_, _) =>
            await UpdateTabFaviconAsync(tab);

        coreWebView.DocumentTitleChanged += (_, _) =>
        {
            if (tab.IsShowingStartPage || tab.ActrContent is not null || tab.PendingRealmAddress is not null)
                return;
            tab.Title = string.IsNullOrWhiteSpace(coreWebView.DocumentTitle)
                ? BrowserStrings.Get("tab.defaultTitle")
                : coreWebView.DocumentTitle;
            SyncActiveTabUi();
            SyncTabStrip();
        };

        coreWebView.ProcessFailed += (_, args) =>
            HandleProcessFailed(tab, args.ProcessFailedKind.ToString());
    }

    /// <summary>
    /// Refreshes the favicon for a tab from WebView2. The tab owns
    /// the decoded bitmap (disposed on replacement and with the tab); on a
    /// failed fetch or undecodable data the previous icon is kept, and the
    /// strip uses a site glyph for tabs that never produce one.
    /// </summary>
    private async Task UpdateTabFaviconAsync(BrowserTab tab)
    {
        if (tab.IsShowingStartPage || tab.WebView.CoreWebView2 is not CoreWebView2 coreWebView)
        {
            return;
        }

        try
        {
            using var faviconStream = await coreWebView.GetFaviconAsync(CoreWebView2FaviconImageFormat.Png);
            if (tab.IsShowingStartPage)
                return;
            if (faviconStream is null || faviconStream.Length == 0)
            {
                tab.Favicon = null;
            }
            else
            {
                using var decodedImage = Image.FromStream(faviconStream);
                // Copy the pixels: GDI+ images keep their source stream
                // alive, and the WebView2 stream is disposed right here.
                tab.Favicon = new Bitmap(decodedImage);
            }
        }
        catch (ArgumentException)
        {
            return;
        }
        catch (NotSupportedException)
        {
            return;
        }
        catch (ObjectDisposedException)
        {
            return;
        }
        catch (InvalidOperationException)
        {
            return;
        }
        catch (COMException)
        {
            return;
        }

        if (tabs.Contains(tab))
        {
            SyncTabStrip();
        }
    }

    /// <summary>
    /// Refreshes the overview snapshot for a tab from WebView2. Skipped
    /// while CoreWebView2 is uninitialized (nothing to capture yet); on a
    /// failed capture or undecodable data the prior bitmap is kept, so a
    /// card degrades to stale-but-real content instead of a placeholder.
    /// The tab owns the decoded bitmap (disposed on replacement and with
    /// the tab).
    /// </summary>
    private async Task CaptureTabSnapshotAsync(BrowserTab tab)
    {
        if (tab.WebView.CoreWebView2 is not CoreWebView2 coreWebView)
        {
            return;
        }

        try
        {
            using var previewStream = new MemoryStream();
            await coreWebView.CapturePreviewAsync(
                CoreWebView2CapturePreviewImageFormat.Png,
                previewStream);
            if (previewStream.Length == 0)
            {
                return;
            }

            previewStream.Position = 0;
            using var decodedImage = Image.FromStream(previewStream);
            // Copy the pixels: GDI+ images keep their source stream alive,
            // and the capture stream is disposed right here.
            tab.Snapshot = new Bitmap(decodedImage);
        }
        catch (ArgumentException)
        {
            return;
        }
        catch (NotSupportedException)
        {
            return;
        }
        catch (ObjectDisposedException)
        {
            return;
        }
        catch (InvalidOperationException)
        {
            return;
        }
        catch (COMException)
        {
            return;
        }

        if (overviewPanel.Visible && tabs.Contains(tab))
        {
            SyncOverview();
        }
    }

    private void HandleWebResourceRequested(CoreWebView2 coreWebView, CoreWebView2WebResourceRequestedEventArgs args)
    {
        if (!contentBlockingEnabled
            || !BrowserContentBlockingPolicy.ShouldBlock(args.Request.Uri, args.ResourceContext.ToString()))
        {
            return;
        }

        args.Response = coreWebView.Environment.CreateWebResourceResponse(
            new MemoryStream(Array.Empty<byte>()),
            BrowserContentBlockingPolicy.BlockedStatusCode,
            BrowserContentBlockingPolicy.BlockedReasonPhrase,
            BrowserContentBlockingPolicy.BlockedResponseHeaders);
    }

    private void HandleProcessFailed(BrowserTab tab, string processFailedKind)
    {
        if (tab.IsShowingStartPage)
            return;

        tab.IsLoading = false;
        if (!BrowserProcessFailurePolicy.ShouldReloadTab(processFailedKind))
        {
            if (activeTab == tab)
            {
                ShowTransientStatus(BrowserProcessFailurePolicy.FormatStatus(processFailedKind));
            }

            SyncActiveTabUi();
            SyncTabStrip();
            return;
        }

        if (activeTab == tab)
        {
            ShowTransientStatus(BrowserProcessFailurePolicy.FormatRecoveryStatus(processFailedKind));
        }

        try
        {
            if (NavigationPolicy.IsHomeAddress(tab.Address))
            {
                NavigateHomeDocument(tab);
            }
            else
            {
                tab.WebView.CoreWebView2.Reload();
                SyncActiveTabUi();
                SyncTabStrip();
            }
        }
        catch (ObjectDisposedException)
        {
            if (activeTab == tab)
            {
                ShowTransientStatus(BrowserProcessFailurePolicy.FormatRecoveryFailedStatus(processFailedKind));
            }
        }
        catch (InvalidOperationException)
        {
            if (activeTab == tab)
            {
                ShowTransientStatus(BrowserProcessFailurePolicy.FormatRecoveryFailedStatus(processFailedKind));
            }
        }
    }

    private void HandleNavigationStarting(BrowserTab tab, CoreWebView2NavigationStartingEventArgs args)
    {
        if (tab.IsShowingStartPage || tab.ActrContent is not null)
        {
            args.Cancel = true;
            return;
        }

        // NavigateToString surfaces app-generated documents as
        // data:text/html navigations that the address allow-list would
        // cancel; the tab-scoped flag lets exactly one such navigation
        // through and is consumed by whichever navigation arrives first.
        var isGeneratedDocument = tab.HasPendingGeneratedDocument
            && NavigationPolicy.IsGeneratedDocumentUri(args.Uri);
        tab.HasPendingGeneratedDocument = false;

        if (!isGeneratedDocument && tab.PendingRealmAddress is not null)
        {
            args.Cancel = true;
            return;
        }

        if (!isGeneratedDocument && NavigationPolicy.TryGetLibraryAddress(args.Uri, out var libraryAddress))
        {
            args.Cancel = true;
            BeginInvoke(() =>
            {
                if (tabs.Contains(tab) && tab.ActrContent is null)
                    NavigateLibraryDocument(tab, libraryAddress);
            });
            return;
        }

        if (!isGeneratedDocument && !NavigationPolicy.IsAllowedNavigationAddress(args.Uri))
        {
            args.Cancel = true;
            tab.IsLoading = false;
            if (activeTab == tab)
            {
                if (!externalProtocolManager.HandleExternalProtocol(args.Uri))
                {
                    ShowTransientStatus(BrowserStrings.Get("status.navigationBlocked"));
                }
            }

            SyncActiveTabUi();
            SyncTabStrip();
            return;
        }

        tab.IsLoading = true;
        tab.WebNavigationId = args.NavigationId;
        if (!isGeneratedDocument
            && !string.Equals(args.Uri, "about:blank", StringComparison.OrdinalIgnoreCase))
        {
            // Generated documents keep their virtual address (e.g.
            // a Realm error page); real navigations adopt the target URI.
            tab.Address = args.Uri;
            tab.IsShowingErrorPage = false;
            tab.ActrOpenError = null;
        }

        if (activeTab == tab)
        {
            // Navigation is one of the three pinned-status dismissal
            // triggers (Escape, click, navigation).
            statusOverlay.HidePinnedStatus();
        }

        SyncActiveTabUi();
        SyncTabStrip();
    }

    /// <summary>
    /// Transient status: hover link targets, ephemeral confirmations.
    /// Auto-hides after a few seconds (Chrome status-bubble behavior).
    /// </summary>
    private void ShowTransientStatus(string status)
    {
        statusOverlay.ShowStatus(status, BrowserStatusKind.Transient);
    }

    /// <summary>
    /// Pinned status: user-invoked results (e.g. the sync status report)
    /// persist until Escape, a click on the overlay, or the next
    /// navigation — a requested status must not vanish unread.
    /// </summary>
    private void ShowPinnedStatus(string status)
    {
        statusOverlay.ShowStatus(status, BrowserStatusKind.Pinned);
    }

    private void SyncStatusBarText(BrowserTab tab)
    {
        if (activeTab != tab || tab.IsNavigating)
        {
            return;
        }

        ShowTransientStatus(tab.WebView.CoreWebView2?.StatusBarText ?? string.Empty);
    }

    private async Task<BrowserTab> CreateAndActivateTabAsync(string? initialAddress, Guid? tabId = null,
        bool focusAddress = false, bool recordActrVisit = true)
    {
        var isStartPage = string.IsNullOrWhiteSpace(initialAddress) || NavigationPolicy.IsHomeAddress(initialAddress);
        var tab = new BrowserTab(tabId) { IsShowingStartPage = isStartPage };
        if (isStartPage)
        {
            tab.WebView.Hide();
            webViewHost.Controls.Add(tab.WebView);
        }
        if (initialAddress is not null && NavigationPolicy.TryGetLibraryAddress(initialAddress, out var libraryAddress))
            tab.Address = libraryAddress;
        tabs.Add(tab);
        ActivateTab(tab.Id);

        await tab.WebView.EnsureCoreWebView2Async(await GetWebViewEnvironmentAsync());
        ConfigureWebView(tab.WebView.CoreWebView2);
        // Applied per tab at creation so tabs and windows opened after a
        // theme flip (including private-window throwaway profiles) start on
        // the current scheme; the Changed cascade re-applies it live.
        ApplyWebViewColorScheme(tab, BrowserThemeManager.Instance.Current);
        WireWebViewEvents(tab, tab.WebView.CoreWebView2);
        tab.HostMessageBridge = new HostMessageBridge(tab.Id, tab.WebView.CoreWebView2, CreateHostBridgeActions());
        await tab.HostMessageBridge.AttachAsync();

        if (!isStartPage)
            NavigateInitialDocument(tab, initialAddress, recordActrVisit);
        if (focusAddress && activeTab == tab)
            toolbar.FocusAddress();
        SyncTabStrip();
        return tab;
    }

    private async Task<CoreWebView2Environment> GetWebViewEnvironmentAsync()
    {
        if (webViewEnvironment is not null)
        {
            return webViewEnvironment;
        }

        webViewEnvironment = await CoreWebView2Environment.CreateAsync(
            userDataFolder: BrowserProfilePolicy.EnsureUserDataFolder(userDataFolder));
        return webViewEnvironment;
    }

    private async Task OpenNewWindowRequestAsync(string requestedAddress)
    {
        if (string.IsNullOrWhiteSpace(requestedAddress))
        {
            await CreateAndActivateTabAsync(null);
            return;
        }

        if (!NavigationPolicy.TryNormalizeAddress(requestedAddress, out var normalizedAddress))
        {
            ShowTransientStatus(BrowserStrings.Get("status.newWindowBlocked"));
            return;
        }

        await CreateAndActivateTabAsync(normalizedAddress);
    }

    private async Task RestoreInitialTabsAsync()
    {
        if (startupOptions.InitialAddresses.Count > 0)
        {
            var initialTabs = new List<BrowserTab>();
            foreach (var initialAddress in startupOptions.InitialAddresses)
            {
                if (!string.IsNullOrWhiteSpace(initialAddress))
                {
                    initialTabs.Add(await CreateAndActivateTabAsync(initialAddress));
                }
            }

            if (initialTabs.Count > 0)
            {
                ActivateTab(initialTabs[0].Id);
                return;
            }
        }

        if (!string.IsNullOrWhiteSpace(startupOptions.InitialUrl))
        {
            await CreateAndActivateTabAsync(startupOptions.InitialUrl);
            return;
        }

        if (!shouldRestoreSession || !startupSettingsSnapshot.RestorePreviousSession)
        {
            await CreateAndActivateTabAsync(null);
            return;
        }

        var snapshot = sessionStore.Load();
        if (snapshot is null)
        {
            await CreateAndActivateTabAsync(null);
            return;
        }

        var restoredTabs = new List<BrowserTab>();
        foreach (var tabSnapshot in snapshot.Tabs)
        {
            var tab = await CreateAndActivateTabAsync(
                tabSnapshot.Address,
                Guid.TryParse(tabSnapshot.Id, out var snapshotTabId) ? snapshotTabId : null,
                recordActrVisit: false);
            if (!tab.IsShowingStartPage)
                tab.Title = tabSnapshot.Title;
            restoredTabs.Add(tab);
        }

        if (restoredTabs.Count == 0)
        {
            await CreateAndActivateTabAsync(null);
            return;
        }

        ActivateTab(restoredTabs[Math.Clamp(snapshot.ActiveTabIndex, 0, restoredTabs.Count - 1)].Id);
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private void RequestNewTab()
    {
        HideTabOverview();
        _ = CreateAndActivateTabAsync(null, focusAddress: true);
    }

    private void RequestCloseActiveTab()
    {
        if (activeTab is not null)
        {
            _ = CloseTabAsync(activeTab.Id);
        }
    }

    private void RequestNewWindow(string? initialUrl = null)
    {
        if (NewWindowRequested is null)
        {
            RequestNewTab();
            ShowTransientStatus(BrowserStrings.Get("status.newWindowUnavailable"));
            return;
        }

        NewWindowRequested.Invoke(this, new BrowserNewWindowRequestedEventArgs(initialUrl));
    }

    private void RequestNewPrivateWindow(string? initialUrl = null)
    {
        if (NewPrivateWindowRequested is null)
        {
            ShowTransientStatus(BrowserStrings.Get("status.privateWindowUnavailable"));
            return;
        }

        NewPrivateWindowRequested.Invoke(this, new BrowserNewWindowRequestedEventArgs(initialUrl));
    }

    private void ReopenClosedTab()
    {
        var snapshot = closedTabs.Pop();
        if (snapshot is null)
        {
            SyncActiveTabUi();
            return;
        }

        _ = ReopenClosedTabAsync(snapshot);
    }

    private async Task ReopenClosedTabAsync(BrowserSessionTabSnapshot snapshot)
    {
        var tab = await CreateAndActivateTabAsync(snapshot.Address);
        if (!tab.IsShowingStartPage)
            tab.Title = snapshot.Title;
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private void DuplicateActiveTab()
    {
        if (activeTab is null)
        {
            SyncActiveTabUi();
            return;
        }

        var snapshot = new BrowserSessionTabSnapshot(activeTab.DisplayTitle, activeTab.Address);
        _ = DuplicateActiveTabAsync(snapshot);
    }

    private async Task DuplicateActiveTabAsync(BrowserSessionTabSnapshot snapshot)
    {
        var tab = await CreateAndActivateTabAsync(snapshot.Address);
        if (!tab.IsShowingStartPage)
            tab.Title = snapshot.Title;
        ShowTransientStatus(BrowserStrings.Get("status.tabDuplicated"));
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private bool TryHandleTabShortcut(Keys keyData)
    {
        var modifiers = keyData & Keys.Modifiers;
        var keyCode = keyData & Keys.KeyCode;

        if (modifiers == (Keys.Control | Keys.Shift) && keyCode == Keys.Tab)
        {
            ActivatePreviousTab();
            return true;
        }

        if (modifiers != Keys.Control)
        {
            return false;
        }

        if (keyCode == Keys.Tab || keyCode == Keys.PageDown)
        {
            ActivateNextTab();
            return true;
        }

        if (keyCode == Keys.PageUp)
        {
            ActivatePreviousTab();
            return true;
        }

        if (TryResolveTabShortcutIndex(keyCode, out var shortcutIndex))
        {
            ActivateTabShortcutIndex(shortcutIndex);
            return true;
        }

        return false;
    }

    private static bool TryResolveTabShortcutIndex(Keys keyCode, out int shortcutIndex)
    {
        shortcutIndex = keyCode switch
        {
            Keys.D1 or Keys.NumPad1 => 0,
            Keys.D2 or Keys.NumPad2 => 1,
            Keys.D3 or Keys.NumPad3 => 2,
            Keys.D4 or Keys.NumPad4 => 3,
            Keys.D5 or Keys.NumPad5 => 4,
            Keys.D6 or Keys.NumPad6 => 5,
            Keys.D7 or Keys.NumPad7 => 6,
            Keys.D8 or Keys.NumPad8 => 7,
            Keys.D9 or Keys.NumPad9 => 8,
            _ => -1,
        };
        return shortcutIndex >= 0;
    }

    private void ActivateTabShortcutIndex(int shortcutIndex)
    {
        if (tabs.Count == 0)
        {
            return;
        }

        var tabIndex = shortcutIndex == 8 ? tabs.Count - 1 : shortcutIndex;
        ActivateTabAtIndex(tabIndex);
    }

    private void ActivateNextTab()
    {
        if (tabs.Count <= 1)
        {
            return;
        }

        var activeIndex = activeTab is null ? -1 : tabs.IndexOf(activeTab);
        ActivateTabAtIndex(activeIndex < 0 ? 0 : (activeIndex + 1) % tabs.Count);
    }

    private void ActivatePreviousTab()
    {
        if (tabs.Count <= 1)
        {
            return;
        }

        var activeIndex = activeTab is null ? 0 : tabs.IndexOf(activeTab);
        ActivateTabAtIndex(activeIndex <= 0 ? tabs.Count - 1 : activeIndex - 1);
    }

    private void ActivateTabAtIndex(int tabIndex)
    {
        if (tabIndex < 0 || tabIndex >= tabs.Count)
        {
            return;
        }

        ActivateTab(tabs[tabIndex].Id);
    }

    private async Task CloseTabAsync(Guid tabId)
    {
        var tabIndex = tabs.FindIndex(tab => tab.Id == tabId);
        if (tabIndex < 0)
        {
            return;
        }

        var tab = tabs[tabIndex];
        closedTabs.Push(new BrowserSessionTabSnapshot(tab.DisplayTitle, tab.Address));
        var wasActive = activeTab == tab;
        if (wasActive)
        {
            isPageFullScreen = false;
            ApplyFullScreenState();
        }

        tabs.RemoveAt(tabIndex);

        if (wasActive)
        {
            activeTab = null;
        }
        webViewHost.Controls.Remove(tab.WebView);

        // Drop the closing tab (and its favicon image, disposed just below)
        // from the strip before the resources go away.
        SyncTabStrip();
        tab.Dispose();

        if (tabs.Count == 0)
        {
            await CreateAndActivateTabAsync(null);
            return;
        }

        if (wasActive)
        {
            var nextIndex = Math.Min(tabIndex, tabs.Count - 1);
            ActivateTab(tabs[nextIndex].Id);
        }
        else
        {
            SyncActiveTabUi();
            SyncTabStrip();
        }
    }

    private void ActivateTab(Guid tabId)
    {
        var tab = tabs.FirstOrDefault(candidate => candidate.Id == tabId);
        if (tab is null)
        {
            return;
        }

        if (activeTab == tab)
        {
            SyncActiveTabUi();
            SyncFullScreenState(tab);
            SyncTabStrip();
            return;
        }

        // Faithful macOS snapshot-on-blur: the outgoing tab's preview
        // capture starts here, while its webview is still parented under
        // the host, so the browser still holds the rendered frame. The
        // capture is skipped when CoreWebView2 is uninitialized and a
        // failure keeps the prior bitmap — background overview cards show
        // real last-seen content, not placeholders.
        if (activeTab is BrowserTab outgoingTab)
        {
            if (outgoingTab.ActrContent is { } actr)
                actr.SetActive(false);
            else if (!outgoingTab.IsShowingStartPage)
            {
                _ = CaptureTabSnapshotAsync(outgoingTab);
                outgoingTab.WebView.Hide();
            }
        }

        startPage.Hide();
        if (tab.IsShowingStartPage)
        {
            ShowStartPage();
        }
        else if (tab.ActrContent is { } incomingActr)
        {
            incomingActr.Presentation.Content.BringToFront();
            incomingActr.SetActive(true);
        }
        else
        {
            ShowTabWebView(tab);
        }
        activeTab = tab;
        if (tab.WebView.CoreWebView2 is not null && !tab.IsNavigating
            && NavigationPolicy.TryGetLibraryAddress(tab.Address, out var libraryAddress))
        {
            NavigateLibraryDocument(tab, libraryAddress);
        }
        SyncActiveTabUi(replaceAddressInput: true);
        SyncFullScreenState(tab);
        SyncTabStrip();
    }

    private void NavigateInitialDocument(BrowserTab tab, string? initialAddress, bool recordActrVisit)
    {
        if (initialAddress is not null && ActrAddressInput.IsActrInput(initialAddress))
        {
            _ = DiscoverRealmAsync(tab, initialAddress, recordActrVisit);
            return;
        }
        if (TryGetActrFile(initialAddress, out var package))
        {
            _ = VerifyLocalActrPackageAsync(package, tab, recordVisit: recordActrVisit);
            return;
        }
        if (initialAddress is not null && NavigationPolicy.TryGetLibraryAddress(initialAddress, out var libraryAddress))
        {
            NavigateLibraryDocument(tab, libraryAddress);
            return;
        }

        if (!string.IsNullOrWhiteSpace(initialAddress)
            && NavigationPolicy.TryNormalizeAddress(initialAddress, out var normalizedAddress))
        {
            tab.Address = normalizedAddress;
            tab.IsShowingErrorPage = false;
            tab.WebView.CoreWebView2.Navigate(normalizedAddress);
            return;
        }

        NavigateHomeDocument(tab);
    }

    private void NavigateHomeDocument()
    {
        if (activeTab is not null)
        {
            NavigateHomeDocument(activeTab);
        }
    }

    /// <summary>
    /// Single entry point for app-generated documents (internal pages,
    /// error pages): marks the pending generated navigation that
    /// HandleNavigationStarting consumes, then hands the HTML to
    /// WebView2. Never call NavigateToString directly.
    /// </summary>
    private void NavigateGeneratedDocument(BrowserTab tab, string html)
    {
        ShowWebContent(tab);
        tab.HasPendingGeneratedDocument = true;
        tab.WebView.NavigateToString(html);
    }

    private void NavigateHomeDocument(BrowserTab tab)
    {
        var wasLoading = tab.IsLoading;
        tab.IsShowingStartPage = true;
        tab.CancelRealmNavigation();
        CloseActrContent(tab);
        tab.WebNavigationId = null;
        tab.HasPendingGeneratedDocument = false;
        tab.IsLoading = false;
        if (wasLoading)
            tab.WebView.CoreWebView2?.Stop();
        tab.Address = NavigationPolicy.HomeAddress;
        tab.Title = BrowserStartPagePolicy.Title;
        tab.IsShowingErrorPage = false;
        tab.ActrOpenError = null;
        tab.Favicon = null;
        tab.Snapshot = null;
        tab.WebView.Hide();
        if (activeTab == tab)
            ShowStartPage();
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private void ShowStartPage()
    {
        bookmarkSnapshot = bookmarkStore.Load();
        var recent = isPrivateWindow ? [] : historyStore.Load().Items;
        startPage.SetContent(BrowserStartPagePolicy.Create(bookmarkSnapshot.Items, recent));
        startPage.BringToFront();
        startPage.Show();
    }

    private void OpenStartPageAddress(string address)
    {
        if (activeTab is not { IsShowingStartPage: true } tab)
            return;

        if (TryNavigateTabAddress(tab, address, out var error))
            FocusActiveContent();
        else
            ShowTransientStatus(error ?? BrowserStrings.Get("status.addressInvalid"));
    }

    private async Task OpenLibraryTabAsync(string address)
    {
        HideTabOverview();
        var existing = tabs.FirstOrDefault(tab => tab.Address == address && tab.PendingRealmAddress is null);
        if (existing is null)
        {
            await CreateAndActivateTabAsync(address);
        }
        else
        {
            ActivateTab(existing.Id);
        }
    }

    private void NavigateLibraryDocument(BrowserTab tab, string address)
    {
        if (address == NavigationPolicy.HistoryAddress)
            NavigateHistoryDocument(tab);
        else
            NavigateBookmarksDocument(tab);
    }

    private void NavigateHistoryDocument(BrowserTab tab)
    {
        tab.Address = NavigationPolicy.HistoryAddress;
        tab.Title = BrowserHistoryDocumentPolicy.Title;
        tab.IsShowingErrorPage = false;
        tab.ActrOpenError = null;
        tab.Favicon = null;
        tab.Snapshot = null;
        try
        {
            NavigateGeneratedDocument(tab, BrowserHistoryDocumentPolicy.BuildDocument(historyStore.LoadVisits(), tab.HistoryPageIndex));
        }
        catch (Exception error) when (error is SqliteException or IOException or UnauthorizedAccessException)
        {
            Trace.TraceWarning("Could not load history ({0}).", error.GetType().Name);
            ShowNavigationError(tab, "Could not load history.");
            return;
        }
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private void NavigateBookmarksDocument(BrowserTab tab)
    {
        bookmarkSnapshot = bookmarkStore.Load();
        tab.Address = NavigationPolicy.BookmarksAddress;
        tab.Title = BrowserBookmarksDocumentPolicy.Title;
        tab.IsShowingErrorPage = false;
        tab.ActrOpenError = null;
        tab.Favicon = null;
        tab.Snapshot = null;
        NavigateGeneratedDocument(tab, BrowserBookmarksDocumentPolicy.BuildDocument(bookmarkSnapshot.Items));
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private void NavigateBack()
    {
        if (activeTab is { IsShowingStartPage: false } tab && tab.WebView.CoreWebView2?.CanGoBack == true)
            tab.WebView.CoreWebView2.GoBack();
    }

    private void NavigateForward()
    {
        if (activeTab is { IsShowingStartPage: false } tab && tab.WebView.CoreWebView2?.CanGoForward == true)
            tab.WebView.CoreWebView2.GoForward();
    }

    private void ReloadOrStopActiveTab()
    {
        if (activeTab?.IsNavigating == true)
        {
            StopLoadingActiveTab();
            return;
        }

        ReloadActiveTab();
    }

    private void ReloadActiveTab()
    {
        if (activeTab is { } target
            && ActrAddressInput.IsActrInput(target.PendingRealmAddress ?? target.Address))
        {
            NavigateAddress(target.PendingRealmAddress ?? target.Address, recordActrVisit: target.ActrContent is null);
            return;
        }
        if (activeTab?.ActrContent is { } actr)
        {
            if (TryGetActrFile(actr.Address, out _))
                _ = VerifyLocalActrPackageAsync(actr.Package.ArchivePath, activeTab, actr.Address,
                    actr.Package.Digest, recordVisit: false);
            return;
        }
        if (activeTab is { IsShowingStartPage: true } home)
        {
            NavigateHomeDocument(home);
            return;
        }
        if (activeTab?.WebView.CoreWebView2 is null)
        {
            return;
        }

        if (NavigationPolicy.IsHistoryAddress(activeTab.Address))
        {
            NavigateHistoryDocument(activeTab);
            return;
        }

        if (NavigationPolicy.IsBookmarksAddress(activeTab.Address))
        {
            NavigateBookmarksDocument(activeTab);
            return;
        }

        if (activeTab.IsShowingErrorPage && TryGetActrFile(activeTab.Address, out var package))
        {
            _ = VerifyLocalActrPackageAsync(package, activeTab);
            return;
        }

        if (activeTab.IsShowingErrorPage
            && NavigationPolicy.TryNormalizeAddress(activeTab.Address, out var retryAddress))
        {
            activeTab.Address = retryAddress;
            activeTab.IsShowingErrorPage = false;
            activeTab.WebView.CoreWebView2.Navigate(retryAddress);
            SyncActiveTabUi();
            SyncTabStrip();
            return;
        }

        if (activeTab.ActrOpenError is null)
            activeTab.WebView.CoreWebView2.Reload();
    }

    private void StopLoadingActiveTab()
    {
        if (activeTab is { PendingRealmAddress: not null } realmTab)
        {
            realmTab.CancelRealmNavigation();
            SyncActiveTabUi(replaceAddressInput: true);
            SyncTabStrip();
            return;
        }
        if (activeTab?.WebView.CoreWebView2 is null || !activeTab.IsLoading)
        {
            return;
        }

        activeTab.WebView.CoreWebView2.Stop();
        activeTab.IsLoading = false;
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private void OpenDeveloperTools()
    {
        activeTab?.WebView.CoreWebView2?.OpenDevToolsWindow();
    }

    private void OpenDownloadsFolder()
    {
        var downloadsDirectory = BrowserDownloadPolicy.GetDefaultDownloadsDirectory();
        if (string.IsNullOrWhiteSpace(downloadsDirectory))
        {
            ShowTransientStatus(BrowserDownloadPolicy.OpenDownloadsFolderFailedStatus);
            return;
        }

        try
        {
            Process.Start(new ProcessStartInfo(downloadsDirectory)
            {
                UseShellExecute = true,
            });
            ShowTransientStatus(BrowserDownloadPolicy.OpenDownloadsFolderStatus);
        }
        catch (ArgumentException)
        {
            ShowTransientStatus(BrowserDownloadPolicy.OpenDownloadsFolderFailedStatus);
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserDownloadPolicy.OpenDownloadsFolderFailedStatus);
        }
        catch (Win32Exception)
        {
            ShowTransientStatus(BrowserDownloadPolicy.OpenDownloadsFolderFailedStatus);
        }
    }

    private void ToggleContentBlocking()
    {
        contentBlockingEnabled = !contentBlockingEnabled;
        appMenu.SetContentBlockingEnabled(contentBlockingEnabled);
        PersistContentBlockingSettings();
        ShowTransientStatus(BrowserContentBlockingPolicy.FormatToggleStatus(contentBlockingEnabled));
    }

    private void PersistContentBlockingSettings()
    {
        try
        {
            contentBlockingStore.Save(contentBlockingStore.CreateSnapshot(contentBlockingEnabled));
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }
    }

    private async Task SyncBrowserDataNowAsync()
    {
        // User-invoked sync: the outcome is pinned so it cannot vanish
        // unread; Escape, a click on it or the next navigation dismisses it.
        ShowTransientStatus(BrowserSyncStatusPolicy.SyncingStatus);
        try
        {
            await browserSyncScheduler.RunNowAsync();
            ShowPinnedStatus(BrowserSyncStatusPolicy.FormatStatusJson(ReadBrowserSyncStatusJson()));
        }
        catch (Exception error)
        {
            ShowPinnedStatus(BrowserSyncStatusPolicy.FailedStatus);
            MessageBox.Show(
                this,
                FormatBrowserSyncError(error),
                BrowserStrings.Get("dialog.syncSettings.title"),
                MessageBoxButtons.OK,
                MessageBoxIcon.Warning);
        }
    }

    private void ConfigureBrowserSyncConnection()
    {
        // Product surface: the provider settings dialog. The endpoint-token
        // dialog is development-only and opens solely from the settings
        // dialog's advanced reference-server link.
        using var dialog = new BrowserSyncSettingsDialog(
            browserSyncProviderSettingsStore,
            browserSyncCredentialStore,
            ReadBrowserSyncStatusJson,
            () => browserSyncCoordinator.LastProviderRoundDiagnosticsJson,
            SyncBrowserDataNowAsync,
            ScheduleBrowserDataSyncAfterConnectionChange,
            CancelPendingBrowserSync,
            ConfigureReferenceServerConnection);
        dialog.ShowDialog(this);
    }

    // Development-only reference path: the endpoint-token dialog keeps the
    // HTTP transport/cycle-request-plan contract executable against the
    // reference sync server. It lost its direct menu entry; the provider
    // settings dialog's advanced link is the only way in.
    private void ConfigureReferenceServerConnection(IWin32Window owner)
    {
        using var dialog = new BrowserSyncConnectionDialog(browserSyncCredentialStore.Load());
        if (dialog.ShowDialog(owner) != DialogResult.OK)
        {
            return;
        }

        if (dialog.ShouldClear)
        {
            browserSyncCredentialStore.ClearSession(dialog.Environment);
            browserSyncScheduler.CancelPendingSync();
            // A status report the user asked for by clearing credentials:
            // pinned, like the syncStatus command result.
            ShowPinnedStatus(BrowserSyncStatusPolicy.FormatStatusJson(ReadBrowserSyncStatusJson()));
            return;
        }

        browserSyncCredentialStore.SaveSession(
            dialog.Environment,
            dialog.AccessToken,
            dialog.BaseUrl);
        ScheduleBrowserDataSyncAfterConnectionChange();
        ShowTransientStatus(BrowserStrings.Get("status.syncCredentialsUpdated"));
    }

    private void ShowBrowserSyncStatus()
    {
        // Pinned overlay instead of a modal box: the user-requested status
        // stays readable until Escape, a click on it, or the next
        // navigation, without blocking the window.
        ShowPinnedStatus(BrowserSyncStatusPolicy.FormatStatusJson(ReadBrowserSyncStatusJson()));
    }

    // Runs after either connection surface changes what sync runs against —
    // a provider folder accepted in the settings dialog or an endpoint
    // session saved in the development dialog.
    private void ScheduleBrowserDataSyncAfterConnectionChange()
    {
        try
        {
            browserSyncScheduler.ScheduleAfterLocalChange(TimeSpan.Zero);
        }
        catch (ObjectDisposedException)
        {
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserSyncStatusPolicy.FailedStatus);
        }
    }

    private void CancelPendingBrowserSync()
    {
        try
        {
            browserSyncScheduler.CancelPendingSync();
        }
        catch (ObjectDisposedException)
        {
        }
    }

    private void ScheduleBrowserDataSyncAfterLocalChange()
    {
        try
        {
            browserSyncScheduler.ScheduleAfterLocalChange();
        }
        catch (ObjectDisposedException)
        {
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserSyncStatusPolicy.FailedStatus);
        }
    }

    private string? ReadBrowserSyncStatusJson()
    {
        try
        {
            return browserSyncScheduler.StatusJson;
        }
        catch (ObjectDisposedException)
        {
            return null;
        }
        catch (InvalidOperationException)
        {
            return null;
        }
        catch (JsonException)
        {
            return null;
        }
    }

    private static string FormatBrowserSyncError(Exception error)
    {
        var message = string.IsNullOrWhiteSpace(error.Message)
            ? error.GetType().Name
            : error.Message;
        return BrowserStrings.Format("dialog.sync.errorFormat", BrowserSyncStatusPolicy.FailedStatus, message);
    }

    private void SetSearchEngine(string engineId)
    {
        try
        {
            searchSettingsSnapshot = searchSettingsStore.CreateSnapshot(engineId);
            searchSettingsStore.Save(searchSettingsSnapshot);
            appMenu.SetSearchEngine(searchSettingsSnapshot.SearchEngineId);
            BrowserSearchEnginePolicy.TryGetEngine(searchSettingsSnapshot.SearchEngineId, out var engine);
            ShowTransientStatus(BrowserStrings.Format("status.searchEngineChanged", engine.DisplayName));
        }
        catch (IOException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.searchEngineUpdateFailed"));
        }
        catch (UnauthorizedAccessException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.searchEngineUpdateFailed"));
        }
    }

    private void SetRestorePreviousSession(bool restorePreviousSession)
    {
        try
        {
            startupSettingsSnapshot = startupSettingsStore.CreateSnapshot(restorePreviousSession);
            startupSettingsStore.Save(startupSettingsSnapshot);
            appMenu.SetRestorePreviousSession(startupSettingsSnapshot.RestorePreviousSession);
            ShowTransientStatus(BrowserStrings.Get(
                startupSettingsSnapshot.RestorePreviousSession
                    ? "status.startupRestoresSession"
                    : "status.startupOpensHome"));
        }
        catch (IOException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.startupSettingUpdateFailed"));
        }
        catch (UnauthorizedAccessException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.startupSettingUpdateFailed"));
        }
    }

    private void OpenLastDownload()
    {
        if (!TryGetLastCompletedDownloadPath(out var filePath))
        {
            return;
        }

        try
        {
            Process.Start(new ProcessStartInfo(filePath)
            {
                UseShellExecute = true,
            });
            ShowTransientStatus(BrowserDownloadPolicy.OpenedLastDownloadStatus);
        }
        catch (ArgumentException)
        {
            ShowTransientStatus(BrowserDownloadPolicy.OpenLastDownloadFailedStatus);
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserDownloadPolicy.OpenLastDownloadFailedStatus);
        }
        catch (Win32Exception)
        {
            ShowTransientStatus(BrowserDownloadPolicy.OpenLastDownloadFailedStatus);
        }
    }

    private void RevealLastDownloadInFolder()
    {
        if (!TryGetLastCompletedDownloadPath(out var filePath))
        {
            return;
        }

        try
        {
            Process.Start(new ProcessStartInfo(
                "explorer.exe",
                BrowserDownloadPolicy.BuildExplorerSelectArguments(filePath))
            {
                UseShellExecute = true,
            });
            ShowTransientStatus(BrowserDownloadPolicy.RevealedLastDownloadStatus);
        }
        catch (ArgumentException)
        {
            ShowTransientStatus(BrowserDownloadPolicy.RevealLastDownloadFailedStatus);
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserDownloadPolicy.RevealLastDownloadFailedStatus);
        }
        catch (Win32Exception)
        {
            ShowTransientStatus(BrowserDownloadPolicy.RevealLastDownloadFailedStatus);
        }
    }

    private bool TryGetLastCompletedDownloadPath(out string filePath)
    {
        if (BrowserDownloadPolicy.TryGetAvailableDownloadFile(
            lastCompletedDownloadPath,
            File.Exists,
            out filePath))
        {
            return true;
        }

        ShowTransientStatus(BrowserDownloadPolicy.FormatUnavailableDownloadStatus(lastCompletedDownloadPath));
        return false;
    }

    private void SetLastCompletedDownload(string filePath)
    {
        lastCompletedDownloadPath = filePath;
        SyncActiveTabUi();
    }

    private void CopyActivePageAddress()
    {
        if (!BrowserPageActionPolicy.TryGetCopyableAddress(activeTab?.Address, out var address))
        {
            ShowTransientStatus(BrowserPageActionPolicy.NoCopyableAddressStatus);
            return;
        }

        try
        {
            Clipboard.SetText(address);
            ShowTransientStatus(BrowserPageActionPolicy.CopiedAddressStatus);
        }
        catch (ExternalException)
        {
            ShowTransientStatus(BrowserPageActionPolicy.NoCopyableAddressStatus);
        }
    }

    private void OpenActivePageInDefaultBrowser()
    {
        if (!BrowserPageActionPolicy.TryGetExternalAddress(activeTab?.Address, out var address))
        {
            ShowTransientStatus(BrowserPageActionPolicy.NoExternalAddressStatus);
            return;
        }

        try
        {
            Process.Start(new ProcessStartInfo(address)
            {
                UseShellExecute = true,
            });
            ShowTransientStatus(BrowserPageActionPolicy.OpenedExternalStatus);
        }
        catch (ArgumentException)
        {
            ShowTransientStatus(BrowserPageActionPolicy.OpenExternalFailedStatus);
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserPageActionPolicy.OpenExternalFailedStatus);
        }
        catch (Win32Exception)
        {
            ShowTransientStatus(BrowserPageActionPolicy.OpenExternalFailedStatus);
        }
    }

    private void ToggleActivePageBookmark()
    {
        if (activeTab is null
            || !BrowserBookmarkStore.TryNormalizeBookmarkAddress(activeTab.Address, out _))
        {
            ShowTransientStatus(BrowserStrings.Get("status.pageNotBookmarkable"));
            return;
        }

        try
        {
            var didChangeBookmarks = false;
            if (IsAddressBookmarked(activeTab.Address))
            {
                if (bookmarkStore.RemoveAddress(activeTab.Address))
                {
                    ShowTransientStatus(BrowserStrings.Get("status.bookmarkRemoved"));
                    didChangeBookmarks = true;
                }
            }
            else
            {
                var title = activeTab.ActrContent is null
                    ? activeTab.WebView.CoreWebView2?.DocumentTitle
                    : activeTab.DisplayTitle;
                if (bookmarkStore.AddOrUpdate(
                        string.IsNullOrWhiteSpace(title) ? activeTab.DisplayTitle : title,
                        activeTab.Address,
                        DateTimeOffset.UtcNow))
                {
                    ShowTransientStatus(BrowserStrings.Get("status.bookmarkAdded"));
                    didChangeBookmarks = true;
                }
            }

            bookmarkSnapshot = bookmarkStore.Load();
            SyncActiveTabUi();
            if (didChangeBookmarks && !ActrAddressInput.TryGetLocalRecordAddress(activeTab.Address, out _))
            {
                ScheduleBrowserDataSyncAfterLocalChange();
            }
        }
        catch (IOException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.bookmarkUpdateFailed"));
        }
        catch (UnauthorizedAccessException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.bookmarkUpdateFailed"));
        }
    }

    private async void OpenLocalFile()
    {
        if (activeTab is null)
        {
            return;
        }

        using var dialog = new OpenFileDialog
        {
            AddExtension = false,
            CheckFileExists = true,
            CheckPathExists = true,
            Filter = BrowserStrings.Get("dialog.openFile.filter"),
            RestoreDirectory = true,
            Title = BrowserStrings.Get("dialog.openFile.title"),
        };

        if (dialog.ShowDialog(this) != DialogResult.OK)
        {
            return;
        }

        if (string.Equals(Path.GetExtension(dialog.FileName), ".actr", StringComparison.OrdinalIgnoreCase))
        {
            await VerifyLocalActrPackageAsync(dialog.FileName);
            return;
        }

        if (!NavigationPolicy.TryNormalizeLocalFilePath(dialog.FileName, out var fileAddress))
        {
            ShowTransientStatus(BrowserStrings.Get("status.fileOpenRejected"));
            return;
        }

        if (!TryNavigateTabAddress(activeTab, fileAddress, out var errorMessage))
        {
            ShowTransientStatus(errorMessage ?? BrowserStrings.Get("status.fileOpenRejected"));
        }
    }

    private async Task VerifyLocalActrPackageAsync(string path, BrowserTab? destination = null,
        string? displayAddress = null, string? expectedDigest = null, bool recordVisit = true)
    {
        if ((destination ?? activeTab) is not { } tab)
            return;
        tab.CancelRealmNavigation();
        using var cancellation = new CancellationTokenSource();
        tab.RealmNavigation = cancellation;
        var address = displayAddress;
        FormClosedEventHandler onClosed = (_, _) => cancellation.Cancel();
        FormClosed += onClosed;
        bool IsCurrent() => !IsDisposed && !Disposing && tabs.Contains(tab) && tab.RealmNavigation == cancellation;
        try
        {
            address ??= new Uri(Path.GetFullPath(path)).AbsoluteUri;
            if (activeTab == tab)
            {
                statusOverlay.HidePinnedStatus();
                ShowTransientStatus(BrowserStrings.Get("status.actr.verifying"));
            }
            var loader = new ActrPackageLoader(
                WindowsAppPaths.GetLocalAppDataRoot(), isPrivateWindow ? userDataFolder : null);
            var launch = await loader.OpenLocalAsync(path, cancellation.Token);
            if (expectedDigest is not null && launch.Digest != expectedDigest)
            {
                launch.Dispose();
                throw new ActrOpenException(ActrOpenFailure.DigestMismatch, "The cached ACTR package differs from the verified launch.");
            }
            if (!IsCurrent())
            {
                launch.Dispose();
                return;
            }
            await PresentActrAsync(tab, address, launch, IsCurrent, cancellation.Token, recordVisit);
        }
        catch (OperationCanceledException) when (cancellation.IsCancellationRequested)
        {
        }
        catch (Exception error) when (error is IOException or InvalidDataException or UnauthorizedAccessException
            or InvalidOperationException or NotSupportedException or ArgumentException
            or TypeInitializationException)
        {
            if (IsCurrent())
                ShowActrOpenFailure(tab, address, ActrOpenFailure.Classify(error, ActrOpenFailure.InvalidPackage), error);
        }
        finally
        {
            FormClosed -= onClosed;
            if (tab.RealmNavigation == cancellation)
                tab.RealmNavigation = null;
        }
    }

    private void PrintActiveTab()
    {
        if (activeTab?.WebView.CoreWebView2 is not CoreWebView2 coreWebView)
        {
            return;
        }

        try
        {
            coreWebView.ShowPrintUI(CoreWebView2PrintDialogKind.System);
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.printUnavailable"));
        }
        catch (ArgumentException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.printUnavailable"));
        }
    }

    private async Task ClearBrowsingDataAsync()
    {
        if (activeTab?.WebView.CoreWebView2?.Profile is not CoreWebView2Profile profile)
        {
            return;
        }

        var result = MessageBox.Show(
            this,
            BrowserBrowsingDataPolicy.ConfirmationMessage,
            BrowserBrowsingDataPolicy.ConfirmationTitle,
            MessageBoxButtons.OKCancel,
            MessageBoxIcon.Warning,
            MessageBoxDefaultButton.Button2);
        if (result != DialogResult.OK)
        {
            return;
        }

        try
        {
            ShowTransientStatus(BrowserBrowsingDataPolicy.ClearingStatus);
            await profile.ClearBrowsingDataAsync(
                CoreWebView2BrowsingDataKinds.AllSite
                | CoreWebView2BrowsingDataKinds.DiskCache
                | CoreWebView2BrowsingDataKinds.BrowsingHistory
                | CoreWebView2BrowsingDataKinds.DownloadHistory);
            ClearLocalHistory();
            ShowTransientStatus(BrowserBrowsingDataPolicy.ClearedStatus);
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserBrowsingDataPolicy.FailedStatus);
        }
        catch (ArgumentException)
        {
            ShowTransientStatus(BrowserBrowsingDataPolicy.FailedStatus);
        }
    }

    private async Task SaveActiveTabAsPdfAsync()
    {
        if (activeTab?.WebView.CoreWebView2 is not CoreWebView2 coreWebView)
        {
            return;
        }

        using var dialog = new SaveFileDialog
        {
            AddExtension = true,
            DefaultExt = "pdf",
            FileName = BrowserPdfPolicy.GetSuggestedFileName(activeTab.DisplayTitle, activeTab.Address),
            Filter = BrowserStrings.Get("dialog.savePdf.filter"),
            OverwritePrompt = true,
            RestoreDirectory = true,
            Title = BrowserStrings.Get("dialog.savePdf.title"),
        };

        if (dialog.ShowDialog(this) != DialogResult.OK)
        {
            return;
        }

        try
        {
            ShowTransientStatus(BrowserStrings.Get("status.savingPdf"));
            var printSettings = webViewEnvironment?.CreatePrintSettings();
            if (printSettings is not null)
            {
                printSettings.ShouldPrintBackgrounds = true;
            }

            var succeeded = await coreWebView.PrintToPdfAsync(dialog.FileName, printSettings);
            ShowTransientStatus(BrowserPdfPolicy.FormatSaveStatus(succeeded, dialog.FileName));
        }
        catch (InvalidOperationException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.savePdfFailed"));
        }
        catch (ArgumentException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.savePdfFailed"));
        }
        catch (IOException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.savePdfFailed"));
        }
        catch (UnauthorizedAccessException)
        {
            ShowTransientStatus(BrowserStrings.Get("status.savePdfFailed"));
        }
    }

    private void ZoomInActiveTab()
    {
        ApplyActiveTabZoom(BrowserZoomPolicy.ZoomIn(GetActiveTabZoomFactor()));
    }

    private void ZoomOutActiveTab()
    {
        ApplyActiveTabZoom(BrowserZoomPolicy.ZoomOut(GetActiveTabZoomFactor()));
    }

    private void ResetActiveTabZoom()
    {
        ApplyActiveTabZoom(BrowserZoomPolicy.Reset());
    }

    private double GetActiveTabZoomFactor()
    {
        return activeTab is null
            ? BrowserZoomPolicy.DefaultZoomFactor
            : BrowserZoomPolicy.Normalize(activeTab.WebView.ZoomFactor);
    }

    private void ApplyActiveTabZoom(double zoomFactor)
    {
        if (activeTab is null)
        {
            return;
        }

        var normalizedZoom = BrowserZoomPolicy.Normalize(zoomFactor);
        activeTab.WebView.ZoomFactor = normalizedZoom;
        ShowTransientStatus(BrowserStrings.Format(
            "status.zoomLevel",
            BrowserZoomPolicy.FormatZoom(normalizedZoom)));
        SyncActiveTabUi();
    }

    private void OpenFindBar()
    {
        if (activeTab is null)
        {
            return;
        }

        findBar.ShowAndFocus();
    }

    private void CloseFindBar()
    {
        findBar.Visible = false;
        FocusActiveContent();
    }

    private void SyncFullScreenState(BrowserTab tab)
    {
        if (activeTab != tab)
        {
            return;
        }

        if (tab.WebView.CoreWebView2?.ContainsFullScreenElement == true)
        {
            isPageFullScreen = true;
        }
        else
        {
            isPageFullScreen = false;
        }

        ApplyFullScreenState();
    }

    private void RequestExitFullScreen()
    {
        if (isPageFullScreen && activeTab?.WebView.CoreWebView2 is CoreWebView2 coreWebView)
        {
            _ = TryExitDocumentFullScreenAsync(coreWebView);
            isPageFullScreen = false;
        }
        else if (isBrowserFullScreen)
        {
            isBrowserFullScreen = false;
        }

        ApplyFullScreenState();
    }

    private static async Task TryExitDocumentFullScreenAsync(CoreWebView2 coreWebView)
    {
        try
        {
            await coreWebView.ExecuteScriptAsync(
                "if (document.fullscreenElement) document.exitFullscreen();");
        }
        catch (InvalidOperationException)
        {
        }
        catch (ArgumentException)
        {
        }
    }

    private void ToggleBrowserFullScreen()
    {
        if (activeTab is null)
        {
            return;
        }

        isBrowserFullScreen = !isBrowserFullScreen;
        ApplyFullScreenState();
    }

    private void ApplyFullScreenState()
    {
        if (isBrowserFullScreen || isPageFullScreen)
        {
            EnterFullScreenMode();
        }
        else
        {
            ExitFullScreenMode();
        }
    }

    private void EnterFullScreenMode()
    {
        if (isFullScreen)
        {
            return;
        }

        windowedFormBorderStyle = FormBorderStyle;
        windowedWindowState = WindowState;
        windowedTopMost = TopMost;
        windowedToolbarVisible = toolbar.Visible;
        windowedFindBarVisible = findBar.Visible;

        SuspendLayout();
        toolbar.Visible = false;
        findBar.Visible = false;
        FormBorderStyle = FormBorderStyle.None;
        WindowState = FormWindowState.Maximized;
        TopMost = true;
        isFullScreen = true;
        ResumeLayout(performLayout: true);
        FocusActiveContent();
    }

    private void ExitFullScreenMode()
    {
        if (!isFullScreen)
        {
            return;
        }

        SuspendLayout();
        FormBorderStyle = windowedFormBorderStyle;
        WindowState = windowedWindowState;
        TopMost = windowedTopMost;
        toolbar.Visible = windowedToolbarVisible;
        findBar.Visible = windowedFindBarVisible;
        isFullScreen = false;
        ResumeLayout(performLayout: true);

        if (findBar.Visible)
        {
            findBar.ShowAndFocus();
        }
        else
        {
            FocusActiveContent();
        }

        SyncActiveTabUi();
    }

    private async Task FindInActiveTabAsync(string query, bool forward)
    {
        if (activeTab?.WebView.CoreWebView2 is null)
        {
            return;
        }

        if (string.IsNullOrWhiteSpace(query))
        {
            ShowTransientStatus(BrowserStrings.Get("status.find.emptyQuery"));
            return;
        }

        lastFindQuery = query;
        var result = await activeTab.WebView.CoreWebView2.ExecuteScriptAsync(
            BrowserFindPolicy.BuildWindowFindScript(query, forward));
        ShowTransientStatus(BrowserStrings.Get(
            BrowserFindPolicy.IsFoundResult(result) ? "status.find.matchFound" : "status.find.noMatch"));
    }

    private void RepeatFind(bool forward)
    {
        var query = findBar.Visible ? findBar.Query : lastFindQuery;
        if (string.IsNullOrWhiteSpace(query))
        {
            OpenFindBar();
            return;
        }

        _ = FindInActiveTabAsync(query, forward);
    }

    private void NavigateAddress(string address, bool recordActrVisit = true)
    {
        if (activeTab is not { } tab)
        {
            return;
        }

        tab.CancelRealmNavigation();
        tab.RetriedActrRenderer = false;
        if (ActrAddressInput.IsActrInput(address))
        {
            _ = DiscoverRealmAsync(tab, address, recordActrVisit);
            FocusActiveContent();
            return;
        }

        if (!BrowserAddressInputPolicy.TryResolveAddressInput(
            address,
            searchSettingsSnapshot.SearchEngineId,
            out var resolvedAddress,
            out _))
        {
            ShowTransientStatus(BrowserStrings.Get("status.addressInvalid"));
            return;
        }

        if (!TryNavigateTabAddress(activeTab, resolvedAddress, out var errorMessage))
        {
            ShowTransientStatus(errorMessage ?? BrowserStrings.Get("status.addressInvalid"));
            return;
        }

        // Chrome/Edge behavior: committing an address hands focus to the
        // page. While the address box keeps focus, SetAddress preserves
        // the user's typing, so without this hand-off a later tab switch
        // would keep showing the stale typed address.
        FocusActiveContent();
    }

#if ACTRIUM_CORE_BINDINGS
    private async Task DiscoverRealmAsync(BrowserTab tab, string input, bool recordVisit = true)
    {
        tab.CancelRealmNavigation();
        using var navigation = new CancellationTokenSource();
        tab.RealmNavigation = navigation;
        tab.PendingRealmAddress = ActrAddressInput.GetPendingAddress(input);
        string priorAddress = tab.Address;
        bool IsCurrent() => !IsDisposed && !Disposing && tabs.Contains(tab)
            && tab.RealmNavigation == navigation && tab.Address == priorAddress;
        try
        {
            if (tab.IsLoading)
            {
                tab.IsLoading = false;
                tab.WebView.CoreWebView2?.Stop();
            }
            if (activeTab == tab)
            {
                statusOverlay.HidePinnedStatus();
                SyncActiveTabUi(replaceAddressInput: true);
                ShowTransientStatus(BrowserStrings.Get("status.actr.discoveringRealm"));
            }
            SyncTabStrip();
            var root = WindowsAppPaths.GetLocalAppDataRoot();
            var discovery = new ActrRealmDiscovery(root);
            var address = await Task.Run(() => ParseRealmInput(discovery, input), navigation.Token);
            if (!IsCurrent())
                return;
            tab.PendingRealmAddress = address.Address;
            if (activeTab == tab)
                SyncActiveTabUi();

            var realm = await Task.Run(async () =>
            {
                var candidate = await discovery.LoadProfileAsync(address, navigation.Token).ConfigureAwait(false);
#if ACTRIUM_RUNTIME_BINDINGS
                await new ActrRealmAdmission(root).AdmitAsync(address, candidate, navigation.Token).ConfigureAwait(false);
#endif
                return candidate;
            }, navigation.Token);
            if (!IsCurrent())
                return;
            if (!discovery.IsCurrent(realm))
                throw new ActrOpenException(ActrOpenFailure.RealmUnverified, "The Realm Profile changed while opening the application.");
#if ACTRIUM_RUNTIME_BINDINGS
            await VerifyRealmFrontForTabAsync(tab, root, realm, IsCurrent, navigation.Token, recordVisit);
#else
            ShowActrOpenFailure(tab, address.Address, ActrOpenFailure.HostFeatureMissing);
#endif
        }
        catch (OperationCanceledException)
        {
            if (IsCurrent() && !navigation.IsCancellationRequested)
                ShowActrOpenFailure(tab, tab.PendingRealmAddress, ActrOpenFailure.DownloadFailed);
        }
        catch (Exception error) when (error is IOException or InvalidDataException or UnauthorizedAccessException
            or InvalidOperationException or TypeInitializationException or System.Text.Json.JsonException)
        {
            if (IsCurrent())
                ShowActrOpenFailure(tab, tab.PendingRealmAddress, ActrOpenFailure.Classify(error), error);
        }
        finally
        {
            if (tab.RealmNavigation == navigation)
            {
                tab.RealmNavigation = null;
                tab.PendingRealmAddress = null;
                if (!IsDisposed && !Disposing)
                {
                    SyncActiveTabUi();
                    SyncTabStrip();
                }
            }
        }
    }

    private static ActrRealmAddress ParseRealmInput(ActrRealmDiscovery discovery, string input)
    {
        try
        {
            return discovery.ParseAddress(input);
        }
        catch (InvalidDataException error)
        {
            throw new ActrOpenException(ActrOpenFailure.InvalidLink, "The ACTR address could not be parsed.", error);
        }
    }

#if ACTRIUM_RUNTIME_BINDINGS
    private async Task VerifyRealmFrontForTabAsync(
        BrowserTab tab, string root, DiscoveredRealm realm, Func<bool> isCurrent, CancellationToken cancellation,
        bool recordVisit)
    {
        string? localFile = null;
        if (ActrRealmFrontLoader.LocalPolicy(realm) is not null)
        {
            if (activeTab != tab || !isCurrent())
                return;
            using var dialog = new OpenFileDialog
            {
                CheckFileExists = true,
                CheckPathExists = true,
                RestoreDirectory = true,
                Filter = BrowserStrings.Get("dialog.actr.localFrontFilter"),
                Title = BrowserStrings.Get("dialog.actr.localFrontTitle"),
            };
            if (dialog.ShowDialog(this) != DialogResult.OK || !isCurrent())
                return;
            localFile = dialog.FileName;
        }

        var loader = new ActrRealmFrontLoader(root, isPrivateWindow ? userDataFolder : null);
        var front = await Task.Run(() => loader.OpenAsync(realm, localFile, cancellation), cancellation);
        if (!isCurrent())
        {
            front.Dispose();
            return;
        }
        var service = new ActrTabService(root, realm, front);
        await PresentActrAsync(tab, realm.Address, front.Launch,
            isCurrent, cancellation, recordVisit, service.ReceiveAsync, service.DisposeAsync, service.BindPublisher,
            front.PublisherIdentity, () => loader.CommitInstalledProfile(realm, front, remember: !isPrivateWindow));
    }
#endif
#else
    private Task DiscoverRealmAsync(BrowserTab tab, string input, bool recordVisit = true)
    {
        var address = ActrAddressInput.GetPendingAddress(input);
        if (activeTab == tab)
            toolbar.SetAddress(address, replaceInput: true);
        var code = address.Length == 0 && !input.TrimStart().StartsWith("ri_", StringComparison.Ordinal)
            ? ActrOpenFailure.InvalidLink
            : ActrOpenFailure.HostFeatureMissing;
        ShowActrOpenFailure(tab, address, code);
        return Task.CompletedTask;
    }
#endif

    private void ShowActrOpenFailure(BrowserTab tab, string? address, string code, Exception? error = null)
    {
        code = BrowserActrErrorPolicy.KnownCode(code);
        var safeAddress = ActrOpenFailure.SafeAddress(address);
        Trace.TraceWarning("ACTR tab {0} reported {1} ({2}).", tab.Id, code, error?.GetType().Name ?? "Host");
        var sameAddress = safeAddress.Length != 0 && tab.ActrContent is { } running
            && ActrOpenFailure.SafeAddress(running.Address) == safeAddress;
        if (!ActrOpenFailure.ShouldReplaceRunningApp(sameAddress, code))
            return;

        tab.PendingRealmAddress = null;
        tab.Address = safeAddress;
        tab.ActrOpenError = code;
        tab.Favicon = null;
        tab.Snapshot = null;
        if (activeTab == tab)
            statusOverlay.HidePinnedStatus();
        DisplayTabError(tab, BrowserActrErrorPolicy.Title(code), BrowserActrErrorPolicy.BuildErrorDocument(code));
        SyncActiveTabUi(replaceAddressInput: true);
    }

    private bool TryNavigateTabAddress(BrowserTab tab, string address, out string? errorMessage)
    {
        tab.CancelRealmNavigation();
        if (NavigationPolicy.IsHomeAddress(address))
        {
            NavigateHomeDocument(tab);
            errorMessage = null;
            return true;
        }
        if (tab.WebView.CoreWebView2 is null)
        {
            errorMessage = BrowserStrings.Get("status.tabNotReady");
            return false;
        }

        if (ActrAddressInput.IsActrInput(address))
        {
            _ = DiscoverRealmAsync(tab, address);
            errorMessage = null;
            return true;
        }
        if (TryGetActrFile(address, out var package))
        {
            _ = VerifyLocalActrPackageAsync(package, tab);
            errorMessage = null;
            return true;
        }
        if (NavigationPolicy.TryGetLibraryAddress(address, out var libraryAddress))
        {
            NavigateLibraryDocument(tab, libraryAddress);
            errorMessage = null;
            return true;
        }

        if (!NavigationPolicy.TryNormalizeAddress(address, out var normalizedAddress))
        {
            errorMessage = BrowserStrings.Get("status.addressNotNormalizable");
            return false;
        }

        ShowWebContent(tab);
        tab.Address = normalizedAddress;
        tab.IsShowingErrorPage = false;
        tab.ActrOpenError = null;
        if (activeTab == tab)
        {
            toolbar.SetAddress(normalizedAddress);
        }

        tab.WebView.CoreWebView2.Navigate(normalizedAddress);
        SyncActiveTabUi();
        SyncTabStrip();
        errorMessage = null;
        return true;
    }

    private static bool TryGetActrFile(string? address, out string path)
    {
        if (Uri.TryCreate(address, UriKind.Absolute, out var uri) && uri.IsFile
            && string.Equals(Path.GetExtension(uri.LocalPath), ".actr", StringComparison.OrdinalIgnoreCase))
        {
            path = uri.LocalPath;
            return true;
        }
        path = string.Empty;
        return false;
    }

    private void ShowNavigationError(BrowserTab tab, string errorStatus)
    {
        tab.ActrOpenError = null;
        DisplayTabError(tab, BrowserNavigationErrorPolicy.DefaultTitle,
            BrowserNavigationErrorPolicy.BuildErrorDocument(tab.Address, errorStatus));
    }

    private void DisplayTabError(BrowserTab tab, string title, string document)
    {
        tab.IsShowingErrorPage = true;
        tab.IsLoading = false;
        tab.Title = title;
        NavigateGeneratedDocument(tab, document);
        SyncActiveTabUi();
        SyncTabStrip();
    }

    private void UpdateWindowTitle(string documentTitle)
    {
        var productTitle = GetProductWindowTitle();
        Text = string.IsNullOrWhiteSpace(documentTitle)
            || documentTitle == BrowserStrings.Get("window.title.product")
            ? productTitle
            : BrowserStrings.Format("window.title.documentFormat", documentTitle, productTitle);
    }

    private string GetProductWindowTitle()
    {
        return BrowserStrings.Get(
            isPrivateWindow ? "window.title.privateProduct" : "window.title.product");
    }

    private void SyncActiveTabUi(bool replaceAddressInput = false)
    {
        if (activeTab is null)
        {
            toolbar.SetAddress(string.Empty);
            toolbar.SetNavigationState(canGoBack: false, canGoForward: false, isLoading: false);
            toolbar.SetBookmarkState(canBookmark: false, isBookmarked: false);
            appMenu.SetNavigationState(
                canGoBack: false,
                canGoForward: false,
                isLoading: false,
                hasActiveTab: false,
                canCopyPageAddress: false,
                canOpenInDefaultBrowser: false,
                canReopenClosedTab: closedTabs.CanReopen,
                canBookmarkPage: false,
                isActivePageBookmarked: false,
                canOpenLastDownload: HasCompletedDownload(),
                canZoomIn: false,
                canZoomOut: false,
                canResetZoom: false);
            UpdateWindowTitle(BrowserStrings.Get("window.title.product"));
            return;
        }

        var webTab = activeTab.ActrContent is null && !activeTab.IsShowingStartPage;
        var canGoBack = webTab && activeTab.WebView.CoreWebView2?.CanGoBack == true;
        var canGoForward = webTab && activeTab.WebView.CoreWebView2?.CanGoForward == true;
        var zoomFactor = GetActiveTabZoomFactor();
        var canCopyPageAddress = BrowserPageActionPolicy.TryGetCopyableAddress(activeTab.Address, out _);
        var canOpenInDefaultBrowser = BrowserPageActionPolicy.TryGetExternalAddress(activeTab.Address, out _);
        var canBookmarkPage = BrowserBookmarkStore.TryNormalizeBookmarkAddress(activeTab.Address, out _);
        var isActivePageBookmarked = canBookmarkPage && IsAddressBookmarked(activeTab.Address);
        toolbar.SetAddress(NavigationPolicy.GetAddressBarText(activeTab.Address, activeTab.PendingRealmAddress),
            replaceInput: replaceAddressInput);
        toolbar.SetNavigationState(
            canGoBack,
            canGoForward,
            activeTab.IsNavigating);
        toolbar.SetBookmarkState(canBookmarkPage, isActivePageBookmarked);
        appMenu.SetNavigationState(
            canGoBack,
            canGoForward,
            activeTab.IsNavigating,
            hasActiveTab: true,
            canCopyPageAddress,
            canOpenInDefaultBrowser,
            canReopenClosedTab: closedTabs.CanReopen,
            canBookmarkPage,
            isActivePageBookmarked,
            canOpenLastDownload: HasCompletedDownload(),
            canZoomIn: webTab && BrowserZoomPolicy.CanZoomIn(zoomFactor),
            canZoomOut: webTab && BrowserZoomPolicy.CanZoomOut(zoomFactor),
            canResetZoom: webTab && BrowserZoomPolicy.CanReset(zoomFactor));
        UpdateWindowTitle(activeTab.DisplayTitle);
    }

    private bool HasCompletedDownload()
    {
        return !string.IsNullOrWhiteSpace(lastCompletedDownloadPath);
    }

    private bool IsAddressBookmarked(string? address)
    {
        if (!BrowserBookmarkStore.TryNormalizeBookmarkAddress(address, out var normalizedAddress))
        {
            return false;
        }

        return bookmarkSnapshot.Items.Any(item =>
            string.Equals(item.Address, normalizedAddress, StringComparison.OrdinalIgnoreCase));
    }

    private void RecordHistoryVisit(BrowserTab tab)
    {
        if (isPrivateWindow)
        {
            return;
        }

        try
        {
            var title = tab.ActrContent is null ? tab.WebView.CoreWebView2?.DocumentTitle : tab.DisplayTitle;
            var recorded = historyStore.AddVisit(
                string.IsNullOrWhiteSpace(title) ? tab.DisplayTitle : title,
                tab.Address,
                DateTimeOffset.UtcNow);
            if (recorded && tab.ActrContent is null)
                ScheduleBrowserDataSyncAfterLocalChange();
            if (recorded && activeTab?.IsShowingStartPage == true)
                ShowStartPage();
        }
        catch (Exception error) when (error is SqliteException or IOException or UnauthorizedAccessException)
        {
            Trace.TraceWarning("Could not record a visit for tab {0} ({1}).", tab.Id, error.GetType().Name);
        }
    }

    private void ClearLocalHistory()
    {
        if (isPrivateWindow)
        {
            return;
        }

        try
        {
            historyStore.Clear();
            if (activeTab?.IsShowingStartPage == true)
                ShowStartPage();
            ScheduleBrowserDataSyncAfterLocalChange();
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }
    }

    private void SyncTabStrip()
    {
        toolbar.TabStrip.UpdateTabs(
            tabs.Select(tab => new BrowserTabHeader(tab.Id, tab.DisplayTitle, tab.IsNavigating, tab.Favicon)).ToList(),
            activeTab?.Id);
        if (overviewPanel.Visible)
        {
            // The overview mirrors the same tab set: every tab strip refresh
            // (title change, close, activation) keeps the open grid current.
            SyncOverview();
        }
    }

    /// <summary>
    /// Pushes the current tab set into the overview grid: titles, cached
    /// snapshots and the active flag. Snapshot bitmaps stay owned (and
    /// disposed) by their BrowserTab; the panel only borrows them.
    /// </summary>
    private void SyncOverview()
    {
        overviewPanel.UpdateCards(
            tabs.Select(tab => new BrowserTabOverviewCard(
                tab.Id,
                tab.DisplayTitle,
                tab.Snapshot,
                tab == activeTab)).ToList());
    }

    private void ToggleTabOverview()
    {
        if (overviewPanel.Visible)
        {
            HideTabOverview();
        }
        else
        {
            ShowTabOverview();
        }
    }

    private void ShowTabOverview()
    {
        // Background cards render the snapshots captured when their tabs
        // lost focus; the active tab gets a fresh capture at open so its
        // card is current (the async refresh re-syncs the visible grid).
        if (activeTab is BrowserTab tab)
        {
            _ = CaptureTabSnapshotAsync(tab);
        }

        SyncOverview();
        overviewPanel.Visible = true;
        // Above the WebView2 child HWND; the status overlay stays topmost.
        overviewPanel.BringToFront();
        statusOverlay.BringToFront();
        toolbar.SetOverviewActive(true);
        overviewPanel.Focus();
    }

    private void HideTabOverview()
    {
        if (!overviewPanel.Visible)
        {
            return;
        }

        overviewPanel.Visible = false;
        toolbar.SetOverviewActive(false);
        FocusActiveContent();
    }

    private HostBridgeActions CreateHostBridgeActions()
    {
        return new HostBridgeActions(
            ActriumCore.LoadStatus,
            OpenTabFromHostAsync,
            CloseTabFromHostAsync,
            SelectTabFromHostAsync,
            NavigateFromHostAsync,
            GetTabsForHost,
            GetActiveTabForHost,
            RemoveBookmarkFromHostAsync,
            RemoveHistoryEntryFromHostAsync,
            SetHistoryPageFromHost);
    }

    private bool SetHistoryPageFromHost(Guid tabId, int index)
    {
        if (index < 0 || activeTab is not { } tab || tab.Id != tabId || tab.Address != NavigationPolicy.HistoryAddress)
            return false;

        tab.HistoryPageIndex = index;
        return true;
    }

    private async Task<HostOpenTabPayload> OpenTabFromHostAsync(Guid sourceTabId, HostOpenTabRequest request)
    {
        var previousActiveTabId = activeTab?.Id;
        var requestedAddress = FirstNonBlank(request.Url, request.Address, request.AppUrl);
        var initialAddress = NormalizeOptionalHostAddress(sourceTabId, requestedAddress);
        var tab = await CreateAndActivateTabAsync(initialAddress);

        if (!string.IsNullOrWhiteSpace(request.Title))
        {
            tab.Title = request.Title.Trim();
            SyncActiveTabUi();
            SyncTabStrip();
        }

        if (request.Activate == false
            && previousActiveTabId is Guid previousId
            && previousId != tab.Id)
        {
            ActivateTab(previousId);
        }

        var payload = BuildHostTabPayload(tab);
        return new HostOpenTabPayload(payload.TabId, payload);
    }

    private async Task<bool> CloseTabFromHostAsync(Guid sourceTabId, HostCloseTabRequest request)
    {
        var targetTabId = ResolveOptionalHostTabId(request.TabId, sourceTabId);
        if (!tabs.Any(tab => tab.Id == targetTabId))
        {
            return false;
        }

        if (targetTabId == sourceTabId)
        {
            BeginInvoke(new MethodInvoker(async () => await CloseTabAsync(targetTabId)));
            return true;
        }

        await CloseTabAsync(targetTabId);
        return true;
    }

    private Task<bool> SelectTabFromHostAsync(HostSelectTabRequest request)
    {
        var targetTabId = ResolveRequiredHostTabId(request.TabId);
        if (!tabs.Any(tab => tab.Id == targetTabId))
        {
            return Task.FromResult(false);
        }

        ActivateTab(targetTabId);
        return Task.FromResult(true);
    }

    private Task<HostTabPayload> NavigateFromHostAsync(Guid sourceTabId, HostNavigateRequest request)
    {
        var targetTabId = ResolveOptionalHostTabId(request.TabId, sourceTabId);
        var targetTab = tabs.FirstOrDefault(tab => tab.Id == targetTabId);
        if (targetTab is null)
        {
            throw new HostBridgeException("unknown_tab", "The requested tab does not exist.");
        }

        var address = FirstNonBlank(request.Url, request.Address);
        if (string.IsNullOrWhiteSpace(address))
        {
            throw new HostBridgeException("invalid_url", "Navigate requires a URL or address.");
        }

        if (!TryNavigateTabAddress(targetTab, address, out var errorMessage))
        {
            throw new HostBridgeException("invalid_url", errorMessage ?? "Enter a valid URL.");
        }

        return Task.FromResult(BuildHostTabPayload(targetTab));
    }

    private HostTabsPayload GetTabsForHost()
    {
        return new HostTabsPayload(
            activeTab?.Id.ToString("D"),
            tabs.Select(BuildHostTabPayload).ToList());
    }

    private HostTabPayload? GetActiveTabForHost()
    {
        return activeTab is null ? null : BuildHostTabPayload(activeTab);
    }

    private Task<bool> RemoveBookmarkFromHostAsync(HostRemoveBookmarkRequest request)
    {
        var address = FirstNonBlank(request.Url, request.Address);
        if (string.IsNullOrWhiteSpace(address))
        {
            throw new HostBridgeException("invalid_url", "Remove bookmark requires a URL or address.");
        }

        try
        {
            var removed = bookmarkStore.RemoveAddress(address);
            bookmarkSnapshot = bookmarkStore.Load();
            SyncActiveTabUi();
            if (removed)
            {
                ShowTransientStatus(BrowserStrings.Get("status.bookmarkRemoved"));
                if (!ActrAddressInput.TryGetLocalRecordAddress(address, out _))
                    ScheduleBrowserDataSyncAfterLocalChange();
            }

            return Task.FromResult(removed);
        }
        catch (IOException)
        {
            throw new HostBridgeException("bookmark_update_failed", "Bookmark update failed.");
        }
        catch (UnauthorizedAccessException)
        {
            throw new HostBridgeException("bookmark_update_failed", "Bookmark update failed.");
        }
    }

    private Task<bool> RemoveHistoryEntryFromHostAsync(HostRemoveHistoryEntryRequest request)
    {
        var address = FirstNonBlank(request.Url, request.Address);
        if (string.IsNullOrWhiteSpace(address))
        {
            throw new HostBridgeException("invalid_url", "Remove history entry requires a URL or address.");
        }

        if (isPrivateWindow)
        {
            return Task.FromResult(false);
        }

        try
        {
            var removed = request.VisitId is { } visitId
                ? historyStore.RemoveVisit(address, visitId)
                : historyStore.RemoveAddress(address);
            if (removed)
            {
                ShowTransientStatus(BrowserStrings.Get("status.historyEntryRemoved"));
                if (!ActrAddressInput.TryGetRestoreAddress(address, out _))
                    ScheduleBrowserDataSyncAfterLocalChange();
            }

            return Task.FromResult(removed);
        }
        catch (IOException)
        {
            throw new HostBridgeException("history_update_failed", "History update failed.");
        }
        catch (UnauthorizedAccessException)
        {
            throw new HostBridgeException("history_update_failed", "History update failed.");
        }
    }

    private HostTabPayload BuildHostTabPayload(BrowserTab tab)
    {
        return new HostTabPayload(
            tab.Id.ToString("D"),
            tab.DisplayTitle,
            tab.Address,
            activeTab == tab,
            tab.IsLoading,
            tab.WebView.CoreWebView2?.CanGoBack == true,
            tab.WebView.CoreWebView2?.CanGoForward == true);
    }

    private string? NormalizeOptionalHostAddress(Guid sourceTabId, string? requestedAddress)
    {
        if (string.IsNullOrWhiteSpace(requestedAddress)
            || NavigationPolicy.IsHomeAddress(requestedAddress))
        {
            return null;
        }

        if (NavigationPolicy.IsHistoryAddress(requestedAddress))
        {
            return NavigationPolicy.HistoryAddress;
        }

        if (NavigationPolicy.IsBookmarksAddress(requestedAddress))
        {
            return NavigationPolicy.BookmarksAddress;
        }

        if (ActrAddressInput.IsActrInput(requestedAddress)
            && ActrAddressInput.TryGetRestoreAddress(requestedAddress, out var actrAddress)
            && CanOpenSavedActrAddress(sourceTabId, actrAddress))
        {
            return actrAddress;
        }

        if (NavigationPolicy.TryNormalizeAddress(requestedAddress, out var normalizedAddress))
        {
            return normalizedAddress;
        }

        throw new HostBridgeException("invalid_url", "Open tab requires a browser-safe URL or address.");
    }

    private bool CanOpenSavedActrAddress(Guid sourceTabId, string address)
    {
        var source = tabs.FirstOrDefault(tab => tab.Id == sourceTabId);
        if (source is null)
            return false;

        if (NavigationPolicy.IsBookmarksAddress(source.Address) && IsAddressBookmarked(address))
            return true;

        return NavigationPolicy.IsHistoryAddress(source.Address)
            && historyStore.Load().Items.Any(item => item.Address == address);
    }

    private static string? FirstNonBlank(params string?[] values)
    {
        return values.FirstOrDefault(value => !string.IsNullOrWhiteSpace(value));
    }

    private static Guid ResolveOptionalHostTabId(string? rawTabId, Guid defaultTabId)
    {
        if (string.IsNullOrWhiteSpace(rawTabId))
        {
            return defaultTabId;
        }

        return ResolveRequiredHostTabId(rawTabId);
    }

    private static Guid ResolveRequiredHostTabId(string? rawTabId)
    {
        if (!Guid.TryParse(rawTabId, out var tabId))
        {
            throw new HostBridgeException("invalid_tab_id", "A valid tabId is required.");
        }

        return tabId;
    }

    private void RestoreWindowState()
    {
        if (!shouldRestoreWindowState)
        {
            return;
        }

        var snapshot = windowStateStore.Load();
        if (snapshot is null)
        {
            return;
        }

        StartPosition = FormStartPosition.Manual;
        Bounds = EnsureVisibleWindowBounds(new Rectangle(
            snapshot.X,
            snapshot.Y,
            snapshot.Width,
            snapshot.Height));

        if (snapshot.IsMaximized)
        {
            WindowState = FormWindowState.Maximized;
        }
    }

    private void PersistWindowState()
    {
        try
        {
            var effectiveWindowState = isFullScreen ? windowedWindowState : WindowState;
            var bounds = effectiveWindowState == FormWindowState.Normal ? Bounds : RestoreBounds;
            windowStateStore.Save(windowStateStore.CreateSnapshot(
                bounds.X,
                bounds.Y,
                bounds.Width,
                bounds.Height,
                effectiveWindowState == FormWindowState.Maximized));
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }
    }

    private static Rectangle EnsureVisibleWindowBounds(Rectangle bounds)
    {
        foreach (var screen in Screen.AllScreens)
        {
            if (screen.WorkingArea.IntersectsWith(bounds))
            {
                return bounds;
            }
        }

        var workingArea = Screen.PrimaryScreen?.WorkingArea ?? bounds;
        var width = workingArea.Width > 0 ? Math.Min(bounds.Width, workingArea.Width) : bounds.Width;
        var height = workingArea.Height > 0 ? Math.Min(bounds.Height, workingArea.Height) : bounds.Height;
        return new Rectangle(
            workingArea.Left + Math.Max(0, (workingArea.Width - width) / 2),
            workingArea.Top + Math.Max(0, (workingArea.Height - height) / 2),
            width,
            height);
    }

    private void PersistSession()
    {
        try
        {
            var activeIndex = 0;
            var tabSnapshots = new List<BrowserSessionTabSnapshot>();
            foreach (var tab in tabs)
            {
                if (tab == activeTab)
                    activeIndex = tabSnapshots.Count;
                if (!string.IsNullOrEmpty(tab.Address) && ActrOpenFailure.ShouldRestoreSession(tab.ActrOpenError))
                    tabSnapshots.Add(new BrowserSessionTabSnapshot(tab.DisplayTitle, tab.Address, tab.Id.ToString("D")));
            }
            activeIndex = Math.Min(activeIndex, Math.Max(0, tabSnapshots.Count - 1));
            sessionStore.SaveTabs(tabSnapshots, activeIndex);
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }
    }

    private void ShowStartupError(Exception error)
    {
        startupFailed = true;
        Trace.TraceError("Could not initialize the browser window ({0}).", error.GetType().Name);
        // Initial Load can fail before Application.Run starts pumping messages.
        BeginInvoke(() =>
        {
            if (Environment.UserInteractive)
                MessageBox.Show(this, BrowserStrings.Get("error.startupWebView"), BrowserStrings.Get("error.cannotStart"),
                    MessageBoxButtons.OK, MessageBoxIcon.Error);
            Close();
        });
    }
}

internal sealed class BrowserNewWindowRequestedEventArgs : EventArgs
{
    public BrowserNewWindowRequestedEventArgs(string? initialUrl)
    {
        InitialUrl = initialUrl;
    }

    public string? InitialUrl { get; }
}

/// <summary>
/// How long a status stays on screen. Transient statuses (hover link
/// targets, ephemeral confirmations) auto-hide after a few seconds; pinned
/// statuses (user-invoked results such as the sync status report) persist
/// until Escape, a click on the overlay, or the next navigation.
/// </summary>
internal enum BrowserStatusKind
{
    Transient,
    Pinned,
}

/// <summary>
/// Bottom-left status bubble above the content host, replacing the removed
/// fixed toolbar status column (macOS structure: no status bar; Chrome
/// detail: a floating status bubble). Lives as a sibling of the web view
/// host and keeps itself glued to its parent's bottom-left corner.
/// </summary>
internal sealed class BrowserStatusOverlay : Label
{
    private const int TransientDurationMilliseconds = 4000;

    private readonly System.Windows.Forms.Timer hideTimer;
    private BrowserTheme theme = BrowserTheme.Light;
    private Control? subscribedParent;

    public BrowserStatusOverlay()
    {
        AutoSize = true;
        Visible = false;
        hideTimer = new System.Windows.Forms.Timer
        {
            Interval = TransientDurationMilliseconds,
        };
        hideTimer.Tick += (_, _) => HideStatus();
        // Clicking a status dismisses it, pinned or not.
        Click += (_, _) => HideStatus();
    }

    public BrowserStatusKind Kind { get; private set; }

    public void ShowStatus(string status, BrowserStatusKind kind)
    {
        hideTimer.Stop();
        if (string.IsNullOrWhiteSpace(status))
        {
            // An empty transient update (e.g. the pointer leaving a link)
            // must not dismiss a pinned result the user asked for.
            if (kind == BrowserStatusKind.Pinned || Kind != BrowserStatusKind.Pinned)
            {
                HideStatus();
            }

            return;
        }

        Kind = kind;
        Text = status;
        Visible = true;
        BringToFront();
        if (kind == BrowserStatusKind.Transient)
        {
            hideTimer.Start();
        }
    }

    public void HideStatus()
    {
        hideTimer.Stop();
        Visible = false;
        Text = string.Empty;
        Kind = BrowserStatusKind.Transient;
    }

    /// <summary>Dismissal trigger for navigations: only a pinned status reacts.</summary>
    public void HidePinnedStatus()
    {
        if (Kind == BrowserStatusKind.Pinned)
        {
            HideStatus();
        }
    }

    public void ApplyTheme(BrowserTheme theme)
    {
        this.theme = theme;
        var dpi = DeviceDpi;
        BackColor = theme.StatusBackground;
        ForeColor = theme.BarForeground;
        Font = BrowserThemeManager.Instance.GetUiFont(dpi);
        Padding = new Padding(
            BrowserTheme.Metrics.Scale(10, dpi),
            BrowserTheme.Metrics.Scale(4, dpi),
            BrowserTheme.Metrics.Scale(10, dpi),
            BrowserTheme.Metrics.Scale(4, dpi));
        Invalidate();
    }

    protected override void OnPaint(PaintEventArgs args)
    {
        base.OnPaint(args);
        // Hairline border so the bubble reads as a surface over any page.
        var thickness = BrowserTheme.Metrics.Scale(BrowserTheme.Metrics.BorderThickness, DeviceDpi);
        using var pen = new Pen(theme.Border, thickness);
        var inset = thickness / 2f;
        args.Graphics.DrawRectangle(pen, inset, inset, Width - thickness, Height - thickness);
    }

    protected override void OnSizeChanged(EventArgs args)
    {
        base.OnSizeChanged(args);
        Reposition();
    }

    protected override void OnParentChanged(EventArgs args)
    {
        base.OnParentChanged(args);
        // Parent already points at the new parent here, so the previous
        // subscription target is tracked explicitly.
        if (subscribedParent is not null)
        {
            subscribedParent.Resize -= OnParentResize;
        }

        subscribedParent = Parent;
        if (subscribedParent is not null)
        {
            subscribedParent.Resize += OnParentResize;
            Reposition();
        }
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing)
        {
            hideTimer.Dispose();
        }

        base.Dispose(disposing);
    }

    private void OnParentResize(object? sender, EventArgs args)
    {
        Reposition();
    }

    private void Reposition()
    {
        if (Parent is Control parent)
        {
            Location = new Point(0, Math.Max(0, parent.ClientSize.Height - Height));
        }
    }
}
