using System.Collections;
using System.Diagnostics;
using System.Reflection;
using System.Text.Json;
using System.Windows.Automation;
using Microsoft.Web.WebView2.WinForms;

internal static partial class Program
{
    private const string HistoryAddress = "about:history";
    private const string BookmarksAddress = "about:bookmarks";

    private static int RunLibraryPagesProbe(Assembly assembly, string profileVariable, string profile, string helper)
    {
        Directory.CreateDirectory(profile);
        Environment.SetEnvironmentVariable(profileVariable, profile);
        Environment.SetEnvironmentVariable("ACTRIUM_WINDOWS_RNW_HELPER", helper);
        ApplicationConfiguration.Initialize();
        using var trace = new ConsoleTraceListener(useErrorStream: true);
        Trace.Listeners.Add(trace);
        var page = WritePage(profile, "rnw-library-bookmark.html");
        var optionsType = assembly.GetType("Actrium.Windows.WindowsStartupOptions", throwOnError: true)!;
        var options = optionsType.GetMethod("FromArgs")!.Invoke(null, [new[] { "--url", HistoryAddress }]);
        var formType = assembly.GetType("Actrium.Windows.MainForm", throwOnError: true)!;
        using var form = (Form)Activator.CreateInstance(formType, options)!;
        var result = 1;
        form.Shown += async (_, _) =>
        {
            try
            {
                await VerifyLibraryPagesAsync(form, assembly, page);
                Console.WriteLine("[ok] RN history and bookmarks render in one Helper, route actions and release it after the last tab closes");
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

    private static void SeedLibrary(Assembly assembly, string page)
    {
        var history = assembly.GetType("Actrium.Windows.BrowserHistoryStore", throwOnError: true)!;
        var historyStore = history.GetMethod("CreateDefault")!.Invoke(null, null)!;
        var time = DateTimeOffset.UtcNow.AddDays(-1);
        var itemType = assembly.GetType("Actrium.Windows.BrowserHistoryItemSnapshot", throwOnError: true)!;
        var fillers = Array.CreateInstance(itemType, 199);
        for (var index = 0; index < fillers.Length; index++)
        {
            var visit = index + 2;
            fillers.SetValue(Activator.CreateInstance(itemType, $"Visit {visit}", $"https://history.example/{visit}",
                time.AddMinutes(visit).ToUnixTimeSeconds(), 1), index);
        }
        var snapshot = history.GetMethod("CreateSnapshot")!.Invoke(historyStore, [fillers]);
        history.GetMethod("Save")!.Invoke(historyStore, [snapshot]);
        for (var visit = 0; visit < 2; visit++)
            history.GetMethod("AddVisit")!.Invoke(historyStore,
                [$"Visit {visit}", "https://history.example/", time.AddMinutes(visit)]);

        var bookmarks = assembly.GetType("Actrium.Windows.BrowserBookmarkStore", throwOnError: true)!;
        var bookmarkStore = bookmarks.GetMethod("CreateDefault")!.Invoke(null, null)!;
        bookmarks.GetMethod("AddOrUpdate")!.Invoke(bookmarkStore, ["Local bookmark", page, time]);
        bookmarks.GetMethod("AddOrUpdate")!.Invoke(bookmarkStore, ["Other bookmark", "https://bookmark.example/", time]);
    }

    private static async Task VerifyLibraryPagesAsync(Form form, Assembly assembly, string page)
    {
        var history = await WaitForLibraryAsync(form, HistoryAddress);
        var historySession = Value(history, "LibraryContent")!;
        using var helper = Process.GetProcessById(LibraryProcessId(historySession));
        CheckLibrary(LibraryItems(historySession).Length == 0, "The history tab should start with an empty list.");
        SeedLibrary(assembly, page);
        await (Task)form.GetType().GetMethod("RefreshLibraryAsync", PrivateInstance)!.Invoke(form, [history, historySession])!;
        CheckLibrary(LibraryItems(historySession).Length == 200, "History should have 200 visits on its first page.");
        await VerifyOverviewFocusAsync(form, history);
        await VerifyPrimaryClickAsync(history, "Older history", () => LibraryItems(historySession).Length == 1);
        await LibraryRequestAsync(form, history, "library.search", new { query = "  VISIT 0 " });
        CheckLibrary((int)Value(history, "HistoryPageIndex")! == 0
            && (string?)Value(LibraryItems(historySession).Single(), "Title") == "Visit 0",
            "Search should reset paging and find the oldest visit.");
        await (Task)form.GetType().GetMethod("RefreshLibraryAsync", PrivateInstance)!.Invoke(form, [history, historySession])!;
        CheckLibrary(LibraryItems(historySession).Length == 1, "Refresh should retain the history search.");
        await LibraryRequestAsync(form, history, "library.search", new { query = " " });
        await LibraryRequestAsync(form, history, "library.page", new { index = 1 });
        var older = LibraryItems(historySession).Single();
        CheckLibrary((string?)Value(older, "Title") == "Visit 0", "The second page should contain the oldest visit.");
        await LibraryRequestAsync(form, history, "library.remove", new { id = Value(older, "Id") });
        var remaining = LibraryItems(historySession);
        CheckLibrary(remaining.Length == 200 && remaining.Any(item => (string?)Value(item, "Title") == "Visit 1")
            && (int)Value(history, "HistoryPageIndex")! == 0,
            "Removing the last visit on a page should preserve the other visits and return to a valid page.");

        await (Task)form.GetType().GetMethod("OpenLibraryTabAsync", PrivateInstance)!.Invoke(form, [BookmarksAddress])!;
        var bookmarks = await WaitForLibraryAsync(form, BookmarksAddress);
        var bookmarksSession = Value(bookmarks, "LibraryContent")!;
        await VerifyThumbnailAsync(history);
        await VerifyThumbnailAsync(bookmarks);
        var previous = (Image)Value(bookmarks, "Snapshot")!;
        form.GetType().GetMethod("ShowTabOverview", PrivateInstance)!.Invoke(form, null);
        await VerifyThumbnailAsync(bookmarks, previous);
        form.GetType().GetMethod("HideTabOverview", PrivateInstance)!.Invoke(form, null);
        previous = (Image)Value(bookmarks, "Snapshot")!;
        var activate = form.GetType().GetMethod("ActivateTab", PrivateInstance)!;
        activate.Invoke(form, [Value(history, "Id")]);
        await VerifyThumbnailAsync(bookmarks, previous);
        activate.Invoke(form, [Value(bookmarks, "Id")]);
        CheckLibrary(helper.Id == LibraryProcessId(bookmarksSession), "The two system pages should share one RNW process.");
        await LibraryRequestAsync(form, bookmarks, "library.search", new { query = "bookmark.example" });
        CheckLibrary(LibraryItems(bookmarksSession).Length == 1, "Search should match the bookmark URL.");
        await VerifyPrimaryClickAsync(bookmarks, "Remove Other bookmark", () => LibraryItems(bookmarksSession).Length == 0);
        await LibraryRequestAsync(form, bookmarks, "library.search", new { query = "" });
        var bookmark = LibraryItems(bookmarksSession).Single();
        CheckLibrary((string?)Value(bookmark, "AppUrl") == page, "Bookmark removal should preserve other bookmarks.");
        await VerifyPrimaryClickAsync(bookmarks, "Local bookmark", () => !ReferenceEquals(ActiveLibraryProbeTab(form), bookmarks));
        await WaitForAsync(() => ((WebView2?)Value(ActiveLibraryProbeTab(form), "WebView"))?.Source?.AbsoluteUri == page,
            "A bookmark should open the local file in a new browser tab.");
        CheckLibrary(!ReferenceEquals(ActiveLibraryProbeTab(form), bookmarks), "Opening a bookmark should use a new tab.");

#if ACTRIUM_CORE_BINDINGS
        await VerifyBookmarkRefreshFromAnotherStoreAsync(form, bookmarks, bookmarksSession);
#endif

        await VerifyDiscoveryReplacesLibraryAsync(form, bookmarks);

        form.GetType().GetMethod("ActivateTab", PrivateInstance)!.Invoke(form, [Value(history, "Id")]);
        form.GetType().GetMethod("ClearLocalHistory", PrivateInstance)!.Invoke(form, null);
        await WaitForAsync(() => LibraryItems(historySession).Length == 0,
            "Clearing browser history should refresh the open RN page.");

        await VerifyLateThumbnailAsync(form, bookmarks);
        CheckLibrary(!helper.HasExited, "The shared Helper should remain available to the history tab.");
        await CloseLibraryProbeTabAsync(form, history);
        await WaitForAsync(() => helper.HasExited, "The shared Helper should exit after both system tabs close.");
    }

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern nint SendMessage(nint window, uint message, nint wParam, nint lParam);

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern nint GetFocus();

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern nint WindowFromPoint(Point point);

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern bool IsChild(nint parent, nint child);

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern void mouse_event(uint flags, uint x, uint y, uint data, nuint extraInfo);

    private static async Task VerifyPrimaryClickAsync(object tab, string label, Func<bool> activated)
    {
        const uint leftClick = 0x02 | 0x04, rightClick = 0x08 | 0x10, middleClick = 0x20 | 0x40;
        var content = (Control)Value(Value(tab, "RendererPresentation")!, "Content")!;
        var handle = content.Handle;
        var bounds = await Task.Run(async () =>
        {
            var root = AutomationElement.FromHandle(handle);
            var condition = new PropertyCondition(AutomationElement.NameProperty, label);
            AutomationElement? target = null;
            await WaitForAsync(() => (target = root.FindFirst(TreeScope.Descendants, condition)) != null,
                $"Could not find {label}.");
            return target!.Current.BoundingRectangle;
        });
        var center = new Point((int)(bounds.Left + bounds.Width / 2), (int)(bounds.Top + bounds.Height / 2));
        var original = Cursor.Position;
        try
        {
            Cursor.Position = center;
            foreach (var (button, flags) in new[] { ("Right", rightClick), ("Middle", middleClick), ("Left", leftClick) })
            {
                CheckLibrary(Cursor.Position == center && IsChild(handle, WindowFromPoint(center)),
                    $"{label} must be visible under the cursor.");
                mouse_event(flags, 0, 0, 0, 0);
                if (flags == leftClick) break;
                await Task.Delay(500);
                CheckLibrary(!activated(), $"{button} click activated {label}.");
            }
            await WaitForAsync(activated, $"Left click did not activate {label}.");
        }
        finally
        {
            Cursor.Position = original;
        }
    }

    private static void VerifyToolbarGap(Form form, Control content)
    {
        const int WmLeftButtonDown = 0x0201, WmLeftButtonUp = 0x0202;
        Control Field(Control owner, string name) =>
            (Control)owner.GetType().GetField(name, PrivateInstance)!.GetValue(owner)!;
        var toolbar = Field(form, "toolbar");
        var add = Field(toolbar, "newTabButton");
        var overview = Field(toolbar, "overviewButton");
        var gap = ((add.Right + overview.Left) / 2) | (toolbar.Height / 2 << 16);
        var focused = GetFocus();
        CheckLibrary(content.ContainsFocus, "History must have focus before clicking the toolbar gap.");
        SendMessage(toolbar.Handle, WmLeftButtonDown, 1, gap);
        SendMessage(toolbar.Handle, WmLeftButtonUp, 0, gap);
        CheckLibrary(GetFocus() == focused, "The gap between New Tab and Overview stole focus.");
    }

    private static async Task VerifyOverviewFocusAsync(Form form, object history)
    {
        const int WmKeyDown = 0x0100, WmKeyUp = 0x0101;
        var renderer = Value(history, "RendererPresentation")!;
        var content = (Control)Value(renderer, "Content")!;
        var capture = renderer.GetType().GetMethod("CaptureSnapshotAsync")!;
        async Task<byte[]> FrameAsync()
        {
            // The native focus ring is drawn asynchronously in the Helper process.
            await Task.Delay(500);
            using var frame = await (Task<Bitmap>)capture.Invoke(renderer, null)!;
            using var stream = new MemoryStream();
            frame.Save(stream, System.Drawing.Imaging.ImageFormat.Bmp);
            return stream.ToArray();
        }

        async Task RoundTripAsync()
        {
            form.GetType().GetMethod("ShowTabOverview", PrivateInstance)!.Invoke(form, null);
            CheckLibrary(!content.ContainsFocus, "Overview did not take focus from history.");
            form.GetType().GetMethod("HideTabOverview", PrivateInstance)!.Invoke(form, null);
            await WaitForAsync(() => content.ContainsFocus && !content.Focused, "History did not regain keyboard input.");
        }

        form.Activate();
        renderer.GetType().GetMethod("RequestFocus")!.Invoke(renderer, null);
        await WaitForAsync(() => content.ContainsFocus && !content.Focused, "History did not receive initial focus.");
        var initial = await FrameAsync();
        await RoundTripAsync();
        CheckLibrary(initial.SequenceEqual(await FrameAsync()), "Overview selected a history control.");

        void PressTab()
        {
            var window = GetFocus();
            SendMessage(window, WmKeyDown, (int)Keys.Tab, 1);
            SendMessage(window, WmKeyUp, (int)Keys.Tab, 1);
        }

        VerifyToolbarGap(form, content);
        PressTab();
        var first = await FrameAsync();
        CheckLibrary(!initial.SequenceEqual(first), "Tab should move focus into history.");
        // Restoring the first control could mask a fallback to first-control navigation.
        PressTab();
        // The search field has no focus ring. Type before Overview and submit after restoring focus.
        var session = Value(history, "LibraryContent")!;
        const uint WmChar = 0x0102;
        foreach (var character in "visit 0")
            SendMessage(GetFocus(), WmChar, character, 1);
        await Task.Delay(500);
        CheckLibrary(LibraryItems(session).Length == 200, "Typing should not filter before Enter.");
        await RoundTripAsync();
        SendMessage(GetFocus(), WmChar, '\r', 1);
        await WaitForAsync(() => LibraryItems(session).Length == 1, "Restored search field did not submit on Enter.");
        PressTab();
        SendMessage(GetFocus(), WmKeyDown, (int)Keys.Space, 1);
        SendMessage(GetFocus(), WmKeyUp, (int)Keys.Space, 1);
        await WaitForAsync(() => LibraryItems(session).Length == 200, "Clear search did not restore history.");
        VerifyRendererShortcut(form, renderer, content);
    }

    private static void VerifyRendererShortcut(Form form, object renderer, Control content)
    {
        var message = (int)renderer.GetType().GetField("ShortcutMessage",
            BindingFlags.NonPublic | BindingFlags.Static)!.GetRawConstantValue()!;
        var toolbar = form.GetType().GetField("toolbar", PrivateInstance)!.GetValue(form)!;
        var address = (TextBox)toolbar.GetType().GetField("addressBox", PrivateInstance)!.GetValue(toolbar)!;
        var focusAddress = (int)(Keys.Control | Keys.L);
        SendMessage(form.Handle, (uint)message, focusAddress, 0);
        CheckLibrary(content.ContainsFocus, "A shortcut from a detached renderer took focus.");
        SendMessage(form.Handle, (uint)message, focusAddress, content.Handle);
        CheckLibrary(address.Focused && address.SelectedText == HistoryAddress, "Renderer Ctrl+L did not select the address.");
        SendMessage(form.Handle, (uint)message, (int)(Keys.Control | Keys.Shift | Keys.A), content.Handle);
        CheckLibrary(address.Focused, "A late shortcut took focus back from the address field.");
    }

    private static async Task VerifyLateThumbnailAsync(Form form, object tab)
    {
        // Control the readback completion independently of scheduled or deduplicated captures.
        var readback = new TaskCompletionSource<Bitmap>(TaskCreationOptions.RunContinuationsAsynchronously);
        var apply = (Task)form.GetType().GetMethod("ApplyRendererSnapshotAsync", PrivateInstance)!
            .Invoke(form, [tab, Value(tab, "RendererPresentation"), readback.Task])!;
        CheckLibrary(!apply.IsCompleted, "The thumbnail must still be pending when the tab closes.");
        await CloseLibraryProbeTabAsync(form, tab);
        using var image = new Bitmap(8, 8);
        readback.SetResult(image);
        await apply;
        CheckLibrary(Value(tab, "Snapshot") is null, "A late thumbnail must not repopulate a closed tab.");
    }

    private static async Task VerifyDiscoveryReplacesLibraryAsync(Form form, object tab)
    {
        const string discoveryAddress = "about:actr-discovery";
        var formType = form.GetType();
        var navigate = formType.GetMethod("TryNavigateTabAddress", PrivateInstance)!;
        formType.GetMethod("ActivateTab", PrivateInstance)!.Invoke(form, [Value(tab, "Id")]);

        void Open(string address)
        {
            object?[] args = [tab, address, null];
            CheckLibrary(navigate.Invoke(form, args) is true, $"Could not navigate to {address}: {args[2]}");
        }

        Open(discoveryAddress);
        await WaitForAsync(() =>
        {
            CheckLibrary(Value(tab, "IsShowingErrorPage") is not true, "ACTR Discovery did not load.");
            return (string?)Value(tab, "Address") == discoveryAddress
                && Value(tab, "ActrContent") is not null && Value(tab, "LibraryContent") is null;
        }, "ACTR Discovery should replace the RN bookmarks view in the same tab.");
        await VerifyThumbnailAsync(tab);

        // With no application tabs, each Refresh registers the picker for source updates.
        var discovery = Value(Value(tab, "ActrContent"), "Discovery")!;
        var picker = discovery.GetType().GetField("publishToPicker", PrivateInstance)!;
        bool Watching() => picker.GetValue(discovery) is not null;
        await WaitForAsync(Watching, "Discovery did not request the initial application list.");
        discovery.GetType().GetMethod("StopWatching")!.Invoke(discovery, null);
        await VerifyPrimaryClickAsync(tab, "Refresh", Watching);

        Open(BookmarksAddress);
        var restored = await WaitForLibraryAsync(form, BookmarksAddress);
        CheckLibrary(ReferenceEquals(tab, restored) && Value(tab, "ActrContent") is null,
            "Returning to bookmarks should replace Discovery in the same tab.");
        Console.WriteLine("[ok] ACTR Discovery and RN bookmarks replace each other in the same tab");
    }

#if ACTRIUM_CORE_BINDINGS
    private static async Task VerifyBookmarkRefreshFromAnotherStoreAsync(Form form, object bookmarks, object session)
    {
        const string address = "actr://realm.example/k7m2q9xh";
        var formType = form.GetType();
        var storeType = formType.Assembly.GetType("Actrium.Windows.BrowserBookmarkStore", throwOnError: true)!;
        // A second window writes through its own store for the same profile.
        var otherStore = storeType.GetMethod("CreateDefault")!.Invoke(null, null)!;
        var added = storeType.GetMethod("AddOrUpdate")!.Invoke(otherStore,
            ["ACTR bookmark from another window", address, DateTimeOffset.UtcNow]);
        CheckLibrary(added is true, "The other store should save the ACTR bookmark.");

        var tabId = Value(bookmarks, "Id");
        formType.GetMethod("ActivateTab", PrivateInstance)!.Invoke(form, [tabId]);
        await WaitForAsync(() => LibraryItems(session).Any(item => (string?)Value(item, "AppUrl") == address),
            "The window should show the new bookmark after switching back to the RN page.");
        var normalized = formType.GetMethod("NormalizeOptionalHostAddress", PrivateInstance)!
            .Invoke(form, [tabId, address]);
        CheckLibrary((string?)normalized == address, "The refreshed ACTR bookmark should pass local navigation checks.");
        Console.WriteLine("[ok] RN bookmark refresh picks up ACTR bookmarks saved by another store for the same profile");
    }
#endif

    private static object? ActiveLibraryProbeTab(Form form) => form.GetType().GetField("activeTab", PrivateInstance)!.GetValue(form);

    private static async Task<object> WaitForLibraryAsync(Form form, string address)
    {
        await WaitForAsync(() =>
        {
            var tab = ActiveLibraryProbeTab(form);
            if ((string?)Value(tab, "Address") != address)
                return false;
            CheckLibrary(Value(tab, "IsShowingErrorPage") is not true, $"Could not render {address}.");
            return Value(Value(tab, "LibraryContent"), "IsReady") is true;
        }, $"{address} did not produce its RN first frame.");
        return ActiveLibraryProbeTab(form)!;
    }

    private static int LibraryProcessId(object session) =>
        (int)Value(session.GetType().GetField("renderer", PrivateInstance)!.GetValue(session), "ProcessId")!;

    private static object[] LibraryItems(object session) => ((IEnumerable)Value(Value(session, "Snapshot"), "Items")!).Cast<object>().ToArray();

    private static async Task LibraryRequestAsync(Form form, object tab, string method, object payload)
    {
        var request = JsonSerializer.SerializeToElement(new { method, payload });
        var session = Value(tab, "LibraryContent") ?? throw new InvalidOperationException("The RN library session closed before the action.");
        await (Task)form.GetType().GetMethod("DispatchLibraryRequestAsync", PrivateInstance)!
            .Invoke(form, [tab, session, request, CancellationToken.None])!;
        // Direct probe requests bypass the renderer's normal response handler.
        await (Task)session.GetType().GetMethod("PublishSnapshotAsync")!.Invoke(session, null)!;
    }

    private static Task CloseLibraryProbeTabAsync(Form form, object tab) =>
        (Task)form.GetType().GetMethod("CloseTabAsync", PrivateInstance)!.Invoke(form, [Value(tab, "Id")])!;

    private static void CheckLibrary(bool condition, string error)
    {
        if (!condition)
            throw new InvalidOperationException(error);
    }
}
