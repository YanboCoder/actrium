using System.Diagnostics;
using System.Text.Json;
using Microsoft.Data.Sqlite;

namespace Actrium.Windows;

internal sealed partial class MainForm
{
    private void NavigateLibraryTab(BrowserTab tab, string address)
    {
        tab.CancelRealmNavigation();
        if (tab.LibraryContent is { } current && current.Address == address)
        {
            if (current.IsReady)
                _ = RefreshLibraryAsync(tab, current);
            return;
        }

        var transferFocus = ContentHasFocus(tab) || (activeTab == tab && findBar.ContainsFocus);
        tab.CloseLibrary();
        CloseActrContent(tab);
        tab.Address = address;
        tab.Title = address == NavigationPolicy.HistoryAddress
            ? BrowserLibrarySnapshot.HistoryTitle : BrowserLibrarySnapshot.BookmarksTitle;
        tab.IsShowingErrorPage = false;
        tab.ActrOpenError = null;
        tab.IsShowingStartPage = false;
        tab.WebNavigationId = null;
        tab.HasPendingGeneratedDocument = false;
        var stopWebNavigation = tab.IsLoading;
        tab.IsLoading = false;
        tab.Favicon = null;
        tab.Snapshot = null;
        if (stopWebNavigation)
            tab.WebView.CoreWebView2?.Stop();
        tab.WebView.Hide();
        if (activeTab == tab)
        {
            startPage.Hide();
            DismissFindBar();
        }
        _ = StartLibraryAsync(tab);
        if (transferFocus)
            DirectFocus(BrowserFocusTarget.Content);
        SyncActiveTabUi();
        SyncFullScreenState(tab);
        SyncTabStrip();
    }

    private async Task StartLibraryAsync(BrowserTab tab)
    {
        BrowserLibrarySession? session = null;
        try
        {
            var canRemove = !isPrivateWindow || tab.Address == NavigationPolicy.BookmarksAddress;
            session = new BrowserLibrarySession(tab.Address, ReadLibrary(tab), canRemove,
                (owner, request, cancellation) => DispatchLibraryRequestAsync(tab, owner, request, cancellation));
            tab.LibraryContent = session;
            var presentation = session.Presentation;
            webViewHost.Controls.Add(presentation.Content);
            if (activeTab == tab)
                presentation.Content.BringToFront();
            else
                presentation.Content.SendToBack();
            presentation.SetActive(activeTab == tab);
            var profile = isPrivateWindow ? userDataFolder : WindowsAppPaths.GetLocalAppDataRoot();
            await session.StartAsync(tab.Id, ++tab.ActrGeneration, profile);
            if (OwnsLibrary(tab, session))
                ScheduleSnapshotCapture(tab, 500);
            if (OwnsLibrary(tab, session) && await session.WaitForFailureAsync() is { } failure
                && OwnsLibrary(tab, session))
                ShowLibraryError(tab, failure);
        }
        catch (Exception error) when (error is IOException or InvalidOperationException or OperationCanceledException
            or NotSupportedException or UnauthorizedAccessException or SqliteException or System.ComponentModel.Win32Exception)
        {
            if (OwnsLibrary(tab, session))
                ShowLibraryError(tab, error.Message);
        }
    }

    private bool OwnsLibrary(BrowserTab tab, BrowserLibrarySession? session) =>
        !IsDisposed && !Disposing && tabs.Contains(tab) && tab.LibraryContent == session;

    private void ShowLibraryError(BrowserTab tab, string reason)
    {
        Trace.TraceWarning("Could not display built-in browser page {0}: {1}", tab.Address, reason);
        ShowNavigationError(tab, "Could not load this page. Reload to try again.");
    }

    private async Task RefreshLibraryAsync(BrowserTab tab, BrowserLibrarySession session)
    {
        try
        {
            session.UpdateSnapshot(ReadLibrary(tab, session.Snapshot.Query));
            await session.PublishSnapshotAsync();
        }
        catch (Exception error) when (error is IOException or InvalidOperationException or OperationCanceledException
            or UnauthorizedAccessException or SqliteException)
        {
            if (OwnsLibrary(tab, session))
                ShowLibraryError(tab, error.Message);
        }
    }

    private BrowserLibrarySnapshot ReadLibrary(BrowserTab tab, string query = "", int? requestedPage = null)
    {
        if (tab.Address == NavigationPolicy.BookmarksAddress)
        {
            bookmarkSnapshot = bookmarkStore.Load();
            return BrowserLibrarySnapshot.Bookmarks(bookmarkSnapshot.Items, query);
        }

        var snapshot = BrowserLibrarySnapshot.History(historyStore.LoadVisits(), requestedPage ?? tab.HistoryPageIndex, query);
        tab.HistoryPageIndex = snapshot.Page!.Index;
        return snapshot;
    }

    private Task<object?> DispatchLibraryRequestAsync(BrowserTab tab, BrowserLibrarySession session,
        JsonElement request, CancellationToken cancellation)
    {
        var completion = new TaskCompletionSource<object?>(TaskCreationOptions.RunContinuationsAsynchronously);
        BeginInvoke(new MethodInvoker(async () =>
        {
            try
            {
                cancellation.ThrowIfCancellationRequested();
                if (!OwnsLibrary(tab, session) || activeTab != tab || !session.IsReady)
                    throw new InvalidOperationException("This library tab is no longer active.");
                completion.SetResult(await HandleLibraryRequestAsync(tab, session, request));
            }
            catch (Exception error)
            {
                completion.SetException(error);
            }
        }));
        return completion.Task.WaitAsync(cancellation);
    }

    private async Task<object?> HandleLibraryRequestAsync(BrowserTab tab, BrowserLibrarySession session,
        JsonElement request)
    {
        var method = request.GetProperty("method").GetString();
        var payload = request.GetProperty("payload");
        var query = session.Snapshot.Query;
        var page = tab.HistoryPageIndex;
        switch (method)
        {
            case "library.open":
                var item = FindLibraryItem(session, payload);
                await OpenTabFromHostAsync(tab.Id, new HostOpenTabRequest { Url = item.AppUrl });
                return null;
            case "library.remove":
                RemoveLibraryItem(session, FindLibraryItem(session, payload));
                break;
            case "library.search":
                if (!payload.TryGetProperty("query", out var text) || text.ValueKind != JsonValueKind.String)
                    throw new InvalidOperationException("Invalid library search.");
                query = text.GetString()!.Trim();
                page = 0;
                break;
            case "library.page":
                if (!payload.TryGetProperty("index", out var index) || index.ValueKind != JsonValueKind.Number
                    || !index.TryGetInt32(out page) || session.Snapshot.Page is not { } current
                    || page < 0 || page >= current.Count)
                    throw new InvalidOperationException("Invalid history page.");
                break;
            default:
                throw new InvalidOperationException("Unknown library action.");
        }
        return session.UpdateSnapshot(ReadLibrary(tab, query, page));
    }

    private static BrowserLibraryItem FindLibraryItem(BrowserLibrarySession session, JsonElement payload)
    {
        var id = payload.TryGetProperty("id", out var value) && value.ValueKind == JsonValueKind.String
            ? value.GetString() : null;
        return session.Snapshot.Items.FirstOrDefault(item => item.Id == id)
            ?? throw new InvalidOperationException("This item is no longer on the current page.");
    }

    private void RemoveLibraryItem(BrowserLibrarySession session, BrowserLibraryItem item)
    {
        var isBookmark = session.Address == NavigationPolicy.BookmarksAddress;
        try
        {
            var removed = isBookmark ? RemoveLibraryBookmark(item.AppUrl) : RemoveLibraryHistoryVisit(item);
            if (!removed)
                return;

            ShowTransientStatus(BrowserStrings.Get(isBookmark ? "status.bookmarkRemoved" : "status.historyEntryRemoved"));
            if (!ActrAddressInput.TryGetLocalRecordAddress(item.AppUrl, out _))
                ScheduleBrowserDataSyncAfterLocalChange();
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or SqliteException)
        {
            throw new InvalidOperationException(isBookmark ? "Bookmark update failed." : "History update failed.", error);
        }
    }

    private bool RemoveLibraryBookmark(string address)
    {
        var removed = bookmarkStore.RemoveAddress(address);
        bookmarkSnapshot = bookmarkStore.Load();
        SyncActiveTabUi();
        return removed;
    }

    private bool RemoveLibraryHistoryVisit(BrowserLibraryItem item)
    {
        if (isPrivateWindow)
            return false;
        return item.VisitId is { } visitId
            ? historyStore.RemoveVisit(item.AppUrl, visitId)
            : historyStore.RemoveAddress(item.AppUrl);
    }
}
