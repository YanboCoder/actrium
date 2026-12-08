using System.Text.Json;
using System.Text.Json.Serialization;
using System.Security.Cryptography;
using Microsoft.Data.Sqlite;

namespace Actrium.Windows;

internal sealed class BrowserSessionStore
{
    private const int CurrentVersion = 1;
    private const int MaxPersistedTabs = 50;

    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web)
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        WriteIndented = true,
    };

    private const string LegacyMigrationKey = "windows_browser_session_json_migrated_v1";

    private readonly BrowserStorageDatabase database;
    private readonly string legacyFilePath;

    public BrowserSessionStore(string filePath)
        : this(BrowserStorageDatabase.CreateForLegacyFile(filePath), filePath)
    {
    }

    internal BrowserSessionStore(BrowserStorageDatabase database, string legacyFilePath)
    {
        this.database = database;
        this.legacyFilePath = legacyFilePath;
    }

    public static BrowserSessionStore CreateDefault()
    {
        return new BrowserSessionStore(
            Path.Combine(WindowsAppPaths.GetLocalAppDataRoot(), "browser-session.json"));
    }

    public BrowserSessionSnapshot? Load()
    {
        try
        {
            ImportLegacySnapshotIfNeeded();
            var storedSnapshot = database.LoadSessionSnapshot(BrowserStorageDatabase.DefaultSessionId);
            var snapshot = NormalizeSnapshot(storedSnapshot);
            return snapshot is null ? null : RestoreActrLayout(snapshot, storedSnapshot);
        }
        catch (SqliteException)
        {
            return null;
        }
        catch (IOException)
        {
            return null;
        }
        catch (UnauthorizedAccessException)
        {
            return null;
        }
    }

    public void Save(BrowserSessionSnapshot snapshot)
    {
        var normalized = NormalizeSnapshot(snapshot, forStorage: true) ?? BrowserSessionSnapshot.Home();
        database.SaveSessionSnapshot(BrowserStorageDatabase.DefaultSessionId, normalized);
    }

    public void SaveTabs(IReadOnlyList<BrowserSessionTabSnapshot> tabs, int activeIndex)
    {
        var actr = new List<ActrSessionTab>();
        var web = new List<BrowserSessionTabSnapshot>();
        var webIndex = 0;
        for (var index = 0; index < Math.Min(MaxPersistedTabs, tabs.Count); index++)
        {
            var tab = tabs[index];
            if (ActrAddressInput.TryGetRestoreAddress(tab.Address, out var restored))
            {
                var id = Guid.TryParse(tab.Id, out var validId) ? validId : Guid.NewGuid();
                var title = string.IsNullOrWhiteSpace(tab.Title) ? "ACTR" : tab.Title.Trim();
                actr.Add(new ActrSessionTab(index, new BrowserSessionTabSnapshot(title[..Math.Min(title.Length, 512)], restored, id.ToString("D"))));
            }
            else
            {
                if (index <= activeIndex) webIndex = web.Count;
                web.Add(tab);
            }
        }
        var browser = CreateSnapshot(web.Count == 0 ? BrowserSessionSnapshot.Home().Tabs : web, webIndex);
        Save(browser);
        if (actr.Count == 0)
        {
            File.Delete(ActrLayoutPath);
            return;
        }
        var layout = new ActrSessionLayout(1, SnapshotKey(browser), activeIndex, web.Count != 0, actr);
        using var staging = new MemoryStream();
        JsonSerializer.Serialize(staging, layout, JsonOptions);
        var candidate = ActrLayoutPath + "." + Guid.NewGuid().ToString("N");
        try
        {
            File.WriteAllBytes(candidate, staging.ToArray());
            File.Move(candidate, ActrLayoutPath, overwrite: true);
        }
        finally
        {
            File.Delete(candidate);
        }
    }

    private string ActrLayoutPath => Path.ChangeExtension(legacyFilePath, "actr.json");

    private BrowserSessionSnapshot RestoreActrLayout(BrowserSessionSnapshot browser, BrowserSessionSnapshot? stored)
    {
        try
        {
            using var stream = File.OpenRead(ActrLayoutPath);
            if (stream.Length > 1024 * 1024)
                return browser;
            var layout = JsonSerializer.Deserialize<ActrSessionLayout>(stream, JsonOptions);
            if (layout is not { Version: 1, Tabs.Count: > 0 and <= MaxPersistedTabs }
                || (layout.BrowserKey != SnapshotKey(browser) && !MatchesLegacyLibraryLayout(layout, browser, stored)))
                return browser;
            return MergeActrLayout(browser, layout);
        }
        catch (Exception error) when (error is IOException or JsonException or UnauthorizedAccessException)
        {
            return browser;
        }
    }

    private static bool MatchesLegacyLibraryLayout(
        ActrSessionLayout layout, BrowserSessionSnapshot browser, BrowserSessionSnapshot? stored)
    {
        if (stored is null || stored.Tabs.Count != browser.Tabs.Count)
            return false;

        var changed = false;
        for (var index = 0; index < stored.Tabs.Count; index++)
        {
            var original = stored.Tabs[index];
            var normalized = browser.Tabs[index];
            if (original.Id != normalized.Id)
                return false;
            if (original.Address == normalized.Address)
                continue;
            if (!NavigationPolicy.TryGetLibraryAddress(original.Address, out var address) || address != normalized.Address)
                return false;
            changed = true;
        }
        return changed && layout.BrowserKey == SnapshotKey(stored);
    }

    private static BrowserSessionSnapshot MergeActrLayout(BrowserSessionSnapshot browser, ActrSessionLayout layout)
    {
        var web = layout.HasWebTabs ? browser.Tabs : [];
        var total = web.Count + layout.Tabs.Count;
        if (total > MaxPersistedTabs)
            return browser;
        var restored = new BrowserSessionTabSnapshot?[total];
        var ids = web.Select(tab => tab.Id).ToHashSet(StringComparer.Ordinal);
        foreach (var item in layout.Tabs)
        {
            if (item?.Tab is null || item.Index < 0 || item.Index >= total || restored[item.Index] is not null
                || !Guid.TryParse(item.Tab.Id, out _) || !ids.Add(item.Tab.Id)
                || !ActrAddressInput.TryGetRestoreAddress(item.Tab.Address, out var address))
                return browser;
            restored[item.Index] = item.Tab with { Address = address };
        }
        var webIndex = 0;
        for (var index = 0; index < restored.Length; index++)
            restored[index] ??= web[webIndex++];
        return browser with
        {
            ActiveTabIndex = Math.Clamp(layout.ActiveIndex, 0, total - 1),
            Tabs = restored.Select(tab => tab!).ToArray(),
        };
    }

    private static string SnapshotKey(BrowserSessionSnapshot snapshot) => Convert.ToHexString(
        SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(snapshot.Tabs.Select(tab => new { tab.Address, tab.Id }))));

    private sealed record ActrSessionTab(int Index, BrowserSessionTabSnapshot Tab);
    private sealed record ActrSessionLayout(
        int Version, string BrowserKey, int ActiveIndex, bool HasWebTabs, IReadOnlyList<ActrSessionTab> Tabs);

    public BrowserSessionSnapshot CreateSnapshot(
        IReadOnlyList<BrowserSessionTabSnapshot> tabs,
        int activeTabIndex)
    {
        var sessionTabs = tabs
            .Take(MaxPersistedTabs)
            .ToList();

        return NormalizeSnapshot(new BrowserSessionSnapshot(CurrentVersion, activeTabIndex, sessionTabs))
            ?? BrowserSessionSnapshot.Home();
    }

    private static readonly Lazy<BrowserDataContractInfo> LibraryAddressContract = new(ActriumCore.LoadBrowserDataContract);

    private static BrowserSessionSnapshot? NormalizeSnapshot(BrowserSessionSnapshot? snapshot, bool forStorage = false)
    {
        // The Rust core owns snapshot normalization (canonical addresses,
        // titles, tab cap, active index clamp, stable tab ids); its output is
        // persisted verbatim. A null core result means the session resolved to
        // no persistable tabs. Unparseable core output is contract drift and
        // must fail loudly.
        var snapshotJson = JsonSerializer.Serialize(MapLibraryAddresses(snapshot, forStorage: true), JsonOptions);
        var normalizedJson = ActriumCore.NormalizeBrowserSessionSnapshotJson(snapshotJson);
        try
        {
            var normalized = JsonSerializer.Deserialize<BrowserSessionSnapshot>(normalizedJson, JsonOptions);
            return forStorage ? normalized : MapLibraryAddresses(normalized, forStorage: false);
        }
        catch (JsonException error)
        {
            throw new InvalidOperationException(
                "Browser session snapshot JSON from the Rust core could not be parsed.",
                error);
        }
    }

    private static BrowserSessionSnapshot? MapLibraryAddresses(BrowserSessionSnapshot? snapshot, bool forStorage)
    {
        if (snapshot?.Tabs is not { } tabs)
            return snapshot;

        return snapshot with { Tabs = tabs.Select(tab => MapLibraryTab(tab, forStorage)).ToArray() };
    }

    private static BrowserSessionTabSnapshot MapLibraryTab(BrowserSessionTabSnapshot tab, bool forStorage)
    {
        if (tab?.Address is not { } address || !NavigationPolicy.TryGetLibraryAddress(address, out var displayAddress))
            return tab!;
        if (!forStorage)
            return tab with { Address = displayAddress };

        var contract = LibraryAddressContract.Value;
        return tab with { Address = displayAddress == NavigationPolicy.HistoryAddress ? contract.HistoryAddress : contract.BookmarksAddress };
    }

    // Validates a single tab for the in-memory closed-tab stack (reopen
    // closed tab); persisted snapshots go through the Rust normalization
    // above instead.
    internal static BrowserSessionTabSnapshot? NormalizeTab(BrowserSessionTabSnapshot tab)
    {
        var title = string.IsNullOrWhiteSpace(tab.Title) ? "New Tab" : tab.Title.Trim();
        var tabId = tab.Id;
        if (ActrAddressInput.TryGetRestoreAddress(tab.Address, out var actrAddress))
            return new BrowserSessionTabSnapshot(title, actrAddress, tabId);
        if (NavigationPolicy.IsHomeAddress(tab.Address))
        {
            return new BrowserSessionTabSnapshot(title, NavigationPolicy.HomeAddress, tabId);
        }

        if (NavigationPolicy.IsHistoryAddress(tab.Address))
        {
            return new BrowserSessionTabSnapshot(title, NavigationPolicy.HistoryAddress, tabId);
        }

        if (NavigationPolicy.IsBookmarksAddress(tab.Address))
        {
            return new BrowserSessionTabSnapshot(title, NavigationPolicy.BookmarksAddress, tabId);
        }

        if (NavigationPolicy.TryNormalizeAddress(tab.Address, out var normalizedAddress))
        {
            return new BrowserSessionTabSnapshot(title, normalizedAddress, tabId);
        }

        return null;
    }

    private void ImportLegacySnapshotIfNeeded()
    {
        if (database.HasMetaFlag(LegacyMigrationKey))
        {
            return;
        }

        if (database.HasSession(BrowserStorageDatabase.DefaultSessionId))
        {
            database.SetMetaFlag(LegacyMigrationKey);
            return;
        }

        var legacySnapshot = LoadLegacySnapshot();
        if (legacySnapshot is null)
        {
            return;
        }

        Save(legacySnapshot);
        database.SetMetaFlag(LegacyMigrationKey);
    }

    private BrowserSessionSnapshot? LoadLegacySnapshot()
    {
        if (!File.Exists(legacyFilePath))
        {
            return null;
        }

        try
        {
            using var stream = File.OpenRead(legacyFilePath);
            var snapshot = JsonSerializer.Deserialize<BrowserSessionSnapshot>(stream, JsonOptions);
            return NormalizeSnapshot(snapshot);
        }
        catch (IOException)
        {
            return null;
        }
        catch (JsonException)
        {
            return null;
        }
        catch (UnauthorizedAccessException)
        {
            return null;
        }
    }
}

internal sealed record BrowserSessionSnapshot(
    int Version,
    int ActiveTabIndex,
    IReadOnlyList<BrowserSessionTabSnapshot> Tabs,
    string OwnerKind = "device",
    string OwnerId = "",
    string SurfaceKind = "windows",
    string SurfaceId = "default")
{
    public static BrowserSessionSnapshot Home()
    {
        return new BrowserSessionSnapshot(
            1,
            0,
            [new BrowserSessionTabSnapshot("Actrium", NavigationPolicy.HomeAddress)]);
    }
}

internal sealed record BrowserSessionTabSnapshot(string Title, string Address, string? Id = null);
