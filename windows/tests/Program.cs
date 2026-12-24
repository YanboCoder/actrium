using System.Drawing;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.Data.Sqlite;

using Actrium.Windows;

const string LegacyHistoryAddress = "actro://history";
const string LegacyBookmarksAddress = "actro://bookmarks";

var tests = new (string Name, Func<Task> Run)[]
{
    ("keeps tab badges readable in both themes", TabSecurityTests.BadgeContrast),
    ("rates connected ACTR endpoints and active dependencies", TabSecurityTests.Endpoints),
    ("uses the four badge colors and verified web state", TabSecurityTests.Web),
    ("refreshes the Discovery picker when a restored app becomes available", ActrDiscoverySessionTests.RefreshesPickerWhenSourceOpensAsync),
    ("keeps Discovery graph and Verifier responses bound to the live Realm source", ActrDiscoverySessionTests.RunAsync),
    ("queries every signed App Profile type once and keeps replicas and missing packages", ActrDiscoverySessionTests.FindsAllProfileInstanceTypesAsync),
    ("keeps large selected files scoped to their document and reads bounded chunks", ActrFileReferenceTests.RunAsync),
    ("persists Guest permission decisions within the verified package and Realm scope", ActrGuestPermissionTests.RunAsync),
    ("routes foreground and background tab focus independently of loading", () =>
    {
        AssertEqual(TabActivation.Background, BrowserFocusPolicy.ForPopup(false, true, true));
        AssertEqual(TabActivation.Background, BrowserFocusPolicy.ForPopup(true, false, false));
        AssertEqual(TabActivation.Select, BrowserFocusPolicy.ForPopup(true, true, false));
        AssertEqual(TabActivation.Select, BrowserFocusPolicy.ForPopup(true, false, true));
        AssertEqual(BrowserFocusTarget.Address, BrowserFocusPolicy.OnActivation(TabActivation.NewBlank, false, true));
        AssertEqual(BrowserFocusTarget.Content, BrowserFocusPolicy.OnActivation(TabActivation.Select, false, true));
        AssertEqual(BrowserFocusTarget.Preserve, BrowserFocusPolicy.OnActivation(TabActivation.Background, false, true));
        AssertEqual(BrowserFocusTarget.Preserve, BrowserFocusPolicy.OnActivation(TabActivation.Select, true, true));
        AssertEqual(BrowserFocusTarget.Preserve, BrowserFocusPolicy.OnActivation(TabActivation.Select, false, false));
        return Task.CompletedTask;
    }),
    ("restores only a valid focus region from the same tab", () =>
    {
        var tab = Guid.NewGuid();
        var before = new BrowserFocusOrigin(tab, BrowserFocusTarget.Find);
        AssertEqual(BrowserFocusTarget.Find, before.Resolve(tab, findVisible: true));
        AssertEqual(BrowserFocusTarget.Content, before.Resolve(tab, findVisible: false));
        AssertEqual(BrowserFocusTarget.Content, before.Resolve(Guid.NewGuid(), findVisible: true));
        return Task.CompletedTask;
    }),
    ("compresses the top tab strip before overflowing it", () =>
    {
        AssertEqual(1204, BrowserToolbarLayoutPolicy.TabStripWidth(1296, 96));
        AssertEqual(0, BrowserToolbarLayoutPolicy.TabStripWidth(100, 192));
        AssertTrue(BrowserToolbarLayoutPolicy.TabWidths([150, 150, 150], 1, 700, 96).SequenceEqual([150, 310, 150]));
        var compact = BrowserToolbarLayoutPolicy.TabWidths([150, 150, 150], 1, 410, 96);
        AssertEqual(410 - 2 * BrowserToolbarLayoutPolicy.TabGap(96), compact.Sum());
        AssertTrue(compact[0] == compact[2] || Math.Abs(compact[0] - compact[2]) == 1);
        AssertTrue(compact[1] >= 230);
        AssertTrue(BrowserToolbarLayoutPolicy.TabWidths([150, 150, 150], 1, 120, 144).SequenceEqual([102, 345, 102]));
        return Task.CompletedTask;
    }),
    ("reveals the selected tab and resolves horizontal drag insertion by midpoint", () =>
    {
        var slots = new[] { new Rectangle(0, 0, 100, 32), new Rectangle(104, 0, 220, 32),
            new Rectangle(328, 0, 100, 32) };
        AssertEqual(178, BrowserToolbarLayoutPolicy.RevealOffset(0, 250, 428, slots[2]));
        AssertEqual(104, BrowserToolbarLayoutPolicy.RevealOffset(178, 250, 428, slots[1]));
        AssertEqual(0, BrowserToolbarLayoutPolicy.RevealOffset(900, 250, 100, slots[0]));
        AssertEqual(0, BrowserToolbarLayoutPolicy.DropIndex(slots, 2, 20));
        AssertEqual(1, BrowserToolbarLayoutPolicy.DropIndex(slots, 0, 270));
        AssertEqual(2, BrowserToolbarLayoutPolicy.DropIndex(slots, 0, 420));
        return Task.CompletedTask;
    }),
    ("folds the strip only while a tab is clipped at an edge", () =>
    {
        // The whole strip fits: the first slot starts at x = 0 and the last
        // ends inside the viewport, so neither edge folds and every tab stays
        // clickable instead of taking the reveal path.
        var fitting = new[] { new Rectangle(0, 0, 120, 32), new Rectangle(124, 0, 120, 32) };
        AssertTrue(BrowserToolbarLayoutPolicy.LeadingFold(fitting, 96) is null);
        AssertTrue(BrowserToolbarLayoutPolicy.TrailingFold(fitting, 244, 96) is null);

        // At the ends of an overflowing strip the edge tab is fully visible
        // and must not fold: offset 0 puts the first slot at x = 0, and the
        // maximum offset puts the last slot's right edge on the viewport edge.
        var leadingEnd = new[] { new Rectangle(0, 0, 120, 32), new Rectangle(124, 0, 120, 32),
            new Rectangle(248, 0, 120, 32) };
        AssertTrue(BrowserToolbarLayoutPolicy.LeadingFold(leadingEnd, 96) is null);
        var leadingEndTrailing = BrowserToolbarLayoutPolicy.TrailingFold(leadingEnd, 240, 96);
        AssertTrue(leadingEndTrailing is not null);
        AssertEqual(1, leadingEndTrailing.GetValueOrDefault().Index);
        var trailingEnd = new[] { new Rectangle(-128, 0, 120, 32), new Rectangle(-4, 0, 120, 32),
            new Rectangle(120, 0, 120, 32) };
        AssertTrue(BrowserToolbarLayoutPolicy.TrailingFold(trailingEnd, 240, 96) is null);

        // Mid-scroll both edge tabs are clipped and report their stack depth.
        var scrolled = new[] { new Rectangle(-64, 0, 120, 32), new Rectangle(60, 0, 120, 32),
            new Rectangle(184, 0, 120, 32) };
        var leading = BrowserToolbarLayoutPolicy.LeadingFold(scrolled, 96);
        AssertTrue(leading is not null);
        var leadingEdge = leading.GetValueOrDefault();
        AssertEqual(0, leadingEdge.Index);
        AssertTrue(leadingEdge.Leading);
        AssertEqual(1, leadingEdge.StackDepth);
        AssertEqual(66, leadingEdge.OffsetX); // pins the clipped edge at the 2px inset
        var trailing = BrowserToolbarLayoutPolicy.TrailingFold(scrolled, 240, 96);
        AssertTrue(trailing is not null);
        var trailingEdge = trailing.GetValueOrDefault();
        AssertEqual(2, trailingEdge.Index);
        AssertTrue(!trailingEdge.Leading);
        AssertEqual(1, trailingEdge.StackDepth);
        return Task.CompletedTask;
    }),
    ("keeps a fully visible neighbour clickable next to a fold", () =>
    {
        // 68 px tabs and a 4 px gap scrolled by 64 px: the leading slot spans
        // [-64, 4) and pins to [2, 70) over the neighbour at [8, 76). Only the
        // sliver the neighbour leaves exposed, [2, 8), belongs to the fold.
        var leadingOverlap = new[]
        {
            new Rectangle(-64, 0, 68, 32),
            new Rectangle(8, 0, 68, 32),
            new Rectangle(80, 0, 68, 32),
        };
        var leadingFold = BrowserToolbarLayoutPolicy.LeadingFold(leadingOverlap, 96);
        AssertTrue(leadingFold is not null);
        var leadingEdge = leadingFold.GetValueOrDefault();
        AssertEqual(66, leadingEdge.OffsetX);
        AssertEqual(
            new Rectangle(2, 0, 68, 32),
            BrowserToolbarLayoutPolicy.PinnedTabBounds(leadingOverlap[leadingEdge.Index], leadingEdge)
        );
        var leadingBounds = BrowserToolbarLayoutPolicy.FoldedTabBounds(leadingOverlap, leadingEdge);
        AssertEqual(new Rectangle(2, 0, 6, 32), leadingBounds);
        AssertTrue(leadingBounds.Contains(new Point(5, 16)));
        AssertTrue(!leadingBounds.Contains(new Point(40, 16))); // the neighbour keeps x = 40
        AssertTrue(leadingOverlap[1].Contains(new Point(40, 16)));
        AssertTrue(BrowserToolbarLayoutPolicy.TrailingFold(leadingOverlap, 160, 96) is null);

        // Trailing mirror: the last slot spans [146, 214) and pins to
        // [90, 158); the neighbour ends at x = 142, so only [142, 158) is
        // exposed.
        var trailingOverlap = new[]
        {
            new Rectangle(-70, 0, 68, 32),
            new Rectangle(2, 0, 68, 32),
            new Rectangle(74, 0, 68, 32),
            new Rectangle(146, 0, 68, 32),
        };
        AssertTrue(BrowserToolbarLayoutPolicy.LeadingFold(trailingOverlap, 96) is null);
        var trailingFold = BrowserToolbarLayoutPolicy.TrailingFold(trailingOverlap, 160, 96);
        AssertTrue(trailingFold is not null);
        var trailingEdge = trailingFold.GetValueOrDefault();
        AssertEqual(3, trailingEdge.Index);
        AssertEqual(
            new Rectangle(90, 0, 68, 32),
            BrowserToolbarLayoutPolicy.PinnedTabBounds(trailingOverlap[trailingEdge.Index], trailingEdge)
        );
        var trailingBounds = BrowserToolbarLayoutPolicy.FoldedTabBounds(trailingOverlap, trailingEdge);
        AssertEqual(new Rectangle(142, 0, 16, 32), trailingBounds);
        AssertTrue(trailingBounds.Contains(new Point(150, 16)));
        AssertTrue(!trailingBounds.Contains(new Point(100, 16))); // the neighbour keeps x = 100
        AssertTrue(trailingOverlap[2].Contains(new Point(100, 16)));
        return Task.CompletedTask;
    }),
    ("round trips a bounded renderer message and detects EOF", async () =>
    {
        const string utf8Text = "\u4F60\u597D\nACTR";
        using var stream = new MemoryStream();
        await ActrRendererProtocol.WriteAsync(stream, new { type = "open", text = utf8Text });
        stream.Position = 0;
        using var message = await ActrRendererProtocol.ReadAsync(stream);
        AssertEqual("open", message!.RootElement.GetProperty("type").GetString());
        AssertEqual(utf8Text, message.RootElement.GetProperty("text").GetString());
        AssertTrue(await ActrRendererProtocol.ReadAsync(stream) is null);
    }),
    ("rejects an invalid renderer frame size before reading its body", async () =>
    {
        using var stream = new MemoryStream([0xff, 0xff, 0xff, 0x7f]);
        try
        {
            using var message = await ActrRendererProtocol.ReadAsync(stream);
        }
        catch (InvalidDataException)
        {
            return;
        }
        throw new InvalidOperationException("The renderer frame size was accepted.");
    }),
    ("restores mixed ACTR and web tabs without storing invite arguments", () =>
    {
        var root = Directory.CreateTempSubdirectory("actrium-session-mixed-");
        try
        {
            var path = Path.Combine(root.FullName, "session.json");
            var store = new BrowserSessionStore(path);
            const string clean = "actr://realm.example/echo";
            var ids = Enumerable.Range(0, 3).Select(_ => Guid.NewGuid().ToString("D")).ToArray();
            store.SaveTabs([
                new BrowserSessionTabSnapshot("Web", "https://example.com/", ids[0]),
                new BrowserSessionTabSnapshot("Realm", clean + "?args=ri_single_use_proof", ids[1]),
                new BrowserSessionTabSnapshot("Other web", "https://example.org/", ids[2])
            ], 1);
            var restored = new BrowserSessionStore(path).Load()!;
            AssertEqual(1, restored.ActiveTabIndex);
            AssertTrue(ids.SequenceEqual(restored.Tabs.Select(tab => tab.Id)));
            AssertEqual(clean, restored.Tabs[1].Address);
            AssertFalse(File.ReadAllText(Path.ChangeExtension(path, "actr.json")).Contains("ri_single_use_proof"));
            store.SaveTabs([new BrowserSessionTabSnapshot("Only ACTR", clean, ids[1])], 0);
            AssertEqual(clean, new BrowserSessionStore(path).Load()!.Tabs.Single().Address);
            store.SaveTabs([new BrowserSessionTabSnapshot("Web only", "https://example.net/")], 0);
            AssertEqual("https://example.net/", new BrowserSessionStore(path).Load()!.Tabs.Single().Address);
        }
        finally
        {
            SqliteConnection.ClearAllPools();
            root.Delete(recursive: true);
        }
        return Task.CompletedTask;
    }),
    ("normalizes bare host to https", () =>
    {
        AssertTrue(NavigationPolicy.TryNormalizeAddress("example.com", out var normalized));
        AssertEqual("https://example.com/", normalized);
        return Task.CompletedTask;
    }),
    ("restores a legacy library address alongside an ACTR tab", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            var store = new BrowserSessionStore(filePath);
            var library = new BrowserSessionTabSnapshot("History", LegacyHistoryAddress, Guid.NewGuid().ToString("D"));
            var actr = new BrowserSessionTabSnapshot("ACTR", "actr://realm.example/echo", Guid.NewGuid().ToString("D"));
            store.SaveTabs([library, actr], 1);

            // Recreate the browser rows and sidecar fingerprint written before the address changed.
            var database = BrowserStorageDatabase.CreateForLegacyFile(filePath);
            database.SaveSessionSnapshot(BrowserStorageDatabase.DefaultSessionId, new BrowserSessionSnapshot(1, 0, [library]));
            var sidecarPath = Path.ChangeExtension(filePath, "actr.json");
            var sidecar = JsonNode.Parse(File.ReadAllText(sidecarPath))!;
            sidecar["browserKey"] = Convert.ToHexString(SHA256.HashData(
                JsonSerializer.SerializeToUtf8Bytes(new[] { new { library.Address, library.Id } })));
            File.WriteAllText(sidecarPath, sidecar.ToJsonString());

            var restored = store.Load()!;
            AssertEqual(1, restored.ActiveTabIndex);
            AssertEqual(library with { Address = "about:history" }, restored.Tabs[0]);
            AssertEqual(actr, restored.Tabs[1]);
        }
        finally
        {
            File.Delete(Path.ChangeExtension(filePath, "actr.json"));
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
    ("preserves allowed absolute url", () =>
    {
        AssertTrue(NavigationPolicy.TryNormalizeAddress("https://example.com/path?q=1", out var normalized));
        AssertEqual("https://example.com/path?q=1", normalized);
        return Task.CompletedTask;
    }),
    ("allows file and about urls", () =>
    {
        AssertTrue(NavigationPolicy.TryNormalizeAddress("about:blank", out var aboutUrl));
        AssertEqual("about:blank", aboutUrl);

        AssertTrue(NavigationPolicy.TryNormalizeAddress("file:///C:/Actrium/index.html", out var fileUrl));
        AssertTrue(fileUrl.StartsWith("file:///", StringComparison.Ordinal));
        return Task.CompletedTask;
    }),
    ("normalizes absolute local file paths", () =>
    {
        var localPath = Path.Combine(Path.GetTempPath(), $"actrium windows test {Guid.NewGuid():N}.html");

        AssertTrue(NavigationPolicy.TryNormalizeLocalFilePath(localPath, out var fileAddress));
        AssertTrue(fileAddress.StartsWith("file:", StringComparison.Ordinal));
        AssertFalse(fileAddress.Contains(' ', StringComparison.Ordinal));

        AssertTrue(NavigationPolicy.TryNormalizeAddress(localPath, out var normalizedAddress));
        AssertEqual(fileAddress, normalizedAddress);
        AssertFalse(NavigationPolicy.TryNormalizeLocalFilePath("relative-file.html", out _));
        return Task.CompletedTask;
    }),
    ("rejects unsafe or ambiguous urls", () =>
    {
        AssertFalse(NavigationPolicy.TryNormalizeAddress("javascript:alert(1)", out _));
        AssertFalse(NavigationPolicy.TryNormalizeAddress("ftp://example.com", out _));
        AssertFalse(NavigationPolicy.TryNormalizeAddress("not a url", out _));
        AssertFalse(NavigationPolicy.TryNormalizeAddress("   ", out _));
        return Task.CompletedTask;
    }),
    ("allows only browser-safe page navigation addresses", () =>
    {
        AssertTrue(NavigationPolicy.IsAllowedNavigationAddress("https://example.com/path"));
        AssertTrue(NavigationPolicy.IsAllowedNavigationAddress("http://localhost:3000"));
        AssertTrue(NavigationPolicy.IsAllowedNavigationAddress("about:blank"));
        AssertTrue(NavigationPolicy.IsAllowedNavigationAddress("file:///C:/Actrium/index.html"));
        AssertFalse(NavigationPolicy.IsAllowedNavigationAddress("javascript:alert(1)"));
        AssertFalse(NavigationPolicy.IsAllowedNavigationAddress("data:text/html,hello"));
        AssertFalse(NavigationPolicy.IsAllowedNavigationAddress("example.com"));
        return Task.CompletedTask;
    }),
    ("recognizes generated document navigation uris", () =>
    {
        // WebView2 NavigateToString surfaces app-generated documents as
        // data:text/html (current runtimes) or about:blank (older ones).
        AssertTrue(NavigationPolicy.IsGeneratedDocumentUri(
            "data:text/html;charset=utf-8;base64,PCFkb2N0eXBlIGh0bWw+"));
        AssertTrue(NavigationPolicy.IsGeneratedDocumentUri("data:text/html,hello"));
        AssertTrue(NavigationPolicy.IsGeneratedDocumentUri("about:blank"));
        AssertTrue(NavigationPolicy.IsGeneratedDocumentUri("DATA:TEXT/HTML,hello"));

        // Everything else stays subject to the address allow-list.
        AssertFalse(NavigationPolicy.IsGeneratedDocumentUri("data:image/png;base64,AAAA"));
        AssertFalse(NavigationPolicy.IsGeneratedDocumentUri("data:text/plain,hello"));
        AssertFalse(NavigationPolicy.IsGeneratedDocumentUri("https://example.com"));
        AssertFalse(NavigationPolicy.IsGeneratedDocumentUri("actro://home"));
        AssertFalse(NavigationPolicy.IsGeneratedDocumentUri(""));
        return Task.CompletedTask;
    }),
    ("classifies external protocol addresses", () =>
    {
        AssertTrue(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("mailto:hello@example.com"));
        AssertTrue(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("tel:+15551234567"));
        AssertTrue(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("ftp://example.com/file.txt"));
        AssertFalse(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("https://example.com"));
        AssertFalse(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("file:///C:/Actrium/index.html"));
        AssertFalse(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("javascript:alert(1)"));
        AssertFalse(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("data:text/html,hello"));
        AssertFalse(BrowserExternalProtocolPolicy.IsExternalProtocolAddress("actro://home"));
        return Task.CompletedTask;
    }),
    ("builds external protocol prompt", () =>
    {
        AssertTrue(BrowserExternalProtocolPolicy.TryCreateExternalProtocolPrompt(
            "mailto:hello@example.com",
            out var prompt));

        AssertEqual("Open external app?", prompt.Title);
        AssertEqual("This page wants to open a mailto link in another app.", prompt.Message);
        AssertEqual("mailto", prompt.Scheme);
        AssertEqual("mailto:hello@example.com", prompt.Address);

        AssertFalse(BrowserExternalProtocolPolicy.TryCreateExternalProtocolPrompt(
            "javascript:alert(1)",
            out _));
        return Task.CompletedTask;
    }),
    ("recognizes home address", () =>
    {
        AssertEqual("about:blank", NavigationPolicy.HomeAddress);
        AssertTrue(NavigationPolicy.IsHomeAddress("ABOUT:blank"));
        AssertTrue(NavigationPolicy.IsHomeAddress(" actro://HOME "));
        AssertFalse(NavigationPolicy.IsHomeAddress("https://actrium.local"));
        return Task.CompletedTask;
    }),
    ("shows a pending Realm address without revealing invites", () =>
    {
        const string target = "actr://realm.example/echo?mode=test";
        var pending = ActrAddressInput.GetPendingAddress(target + "&%61rgs=private-invite#details");
        AssertEqual(target + "#details", pending);
        AssertEqual(pending, NavigationPolicy.GetAddressBarText("https://previous.example/", pending));
        AssertEqual("", NavigationPolicy.GetAddressBarText(NavigationPolicy.HomeAddress));
        AssertEqual("", NavigationPolicy.GetAddressBarText("actro://home"));
        AssertEqual("", ActrAddressInput.GetPendingAddress("ri_private-invite"));
        AssertEqual("", ActrAddressInput.GetPendingAddress("actr://secret@realm.example/echo"));
        AssertEqual("https://previous.example/", NavigationPolicy.GetAddressBarText("https://previous.example/"));
        return Task.CompletedTask;
    }),
    ("recognizes and canonicalizes both library addresses and their legacy aliases", () =>
    {
        AssertEqual("about:history", NavigationPolicy.HistoryAddress);
        AssertEqual("about:bookmarks", NavigationPolicy.BookmarksAddress);
        AssertTrue(NavigationPolicy.IsHistoryAddress(" about:HISTORY "));
        AssertTrue(NavigationPolicy.IsBookmarksAddress(" about:BOOKMARKS "));
        AssertTrue(NavigationPolicy.IsHistoryAddress(" actro://HISTORY "));
        AssertTrue(NavigationPolicy.IsInternalAddress(LegacyHistoryAddress));
        AssertTrue(NavigationPolicy.IsBookmarksAddress(" actro://BOOKMARKS "));
        AssertTrue(NavigationPolicy.IsInternalAddress(LegacyBookmarksAddress));
        AssertTrue(NavigationPolicy.TryNormalizeAddress(LegacyHistoryAddress, out var history));
        AssertEqual("about:history", history);
        AssertTrue(NavigationPolicy.TryNormalizeAddress("about:BOOKMARKS", out var bookmarks));
        AssertEqual("about:bookmarks", bookmarks);
        AssertFalse(NavigationPolicy.IsInternalAddress("https://actrium.local/history"));
        return Task.CompletedTask;
    }),
    ("routes ACTR Discovery as an internal system page", () =>
    {
        const string url = "about:actr-discovery";
        AssertTrue(NavigationPolicy.TryGetSystemPageAddress(" ABOUT:ACTR-DISCOVERY ", out var canonical));
        AssertEqual(url, canonical);
        AssertTrue(NavigationPolicy.IsInternalAddress(url));
        var id = Guid.NewGuid();
        var detail = $"{url}/{id:D}";
        AssertTrue(NavigationPolicy.TryGetSystemPageAddress(detail, out canonical));
        AssertEqual(detail, canonical);
        AssertTrue(NavigationPolicy.TryGetDiscoveryAddress(detail, out var source));
        AssertEqual(id, source!.Value);
        AssertTrue(NavigationPolicy.TryGetSystemPageAddress(url + "/invalid", out canonical));
        AssertEqual(url, canonical);
        AssertFalse(NavigationPolicy.TryGetSystemPageAddress(url + "-other", out _));
        AssertFalse(NavigationPolicy.TryGetLibraryAddress(url, out _));
        AssertFalse(NavigationPolicy.TryGetSystemPageAddress("https://example.com/about:actr-discovery", out _));
        return Task.CompletedTask;
    }),
    ("protects address edits and IME composition while tracking navigation", BrowserAddressEditStateTests.RunAsync),
    ("resolves address bar urls without search", () =>
    {
        AssertTrue(BrowserAddressInputPolicy.TryResolveAddressInput("example.com/docs", out var resolved, out var isSearch));
        AssertEqual("https://example.com/docs", resolved);
        AssertFalse(isSearch);

        AssertTrue(BrowserAddressInputPolicy.TryResolveAddressInput(" actro://HOME ", out var homeAddress, out var isHomeSearch));
        AssertEqual(NavigationPolicy.HomeAddress, homeAddress);
        AssertFalse(isHomeSearch);

        AssertTrue(BrowserAddressInputPolicy.TryResolveAddressInput(" actro://HISTORY ", out var historyAddress, out var isHistorySearch));
        AssertEqual(NavigationPolicy.HistoryAddress, historyAddress);
        AssertFalse(isHistorySearch);

        AssertTrue(BrowserAddressInputPolicy.TryResolveAddressInput(" actro://BOOKMARKS ", out var bookmarksAddress, out var isBookmarksSearch));
        AssertEqual(NavigationPolicy.BookmarksAddress, bookmarksAddress);
        AssertFalse(isBookmarksSearch);
        return Task.CompletedTask;
    }),
    ("resolves address bar search queries", () =>
    {
        AssertTrue(BrowserAddressInputPolicy.TryResolveAddressInput("actrium browser client", out var resolved, out var isSearch));
        AssertEqual($"{BrowserAddressInputPolicy.DefaultSearchUrlPrefix}actrium%20browser%20client", resolved);
        AssertTrue(isSearch);

        AssertTrue(BrowserAddressInputPolicy.TryResolveAddressInput("actrium browser client", "bing", out var bingResolved, out var isBingSearch));
        AssertEqual("https://www.bing.com/search?q=actrium%20browser%20client", bingResolved);
        AssertTrue(isBingSearch);
        return Task.CompletedTask;
    }),
    ("does not search explicit unsafe address schemes", () =>
    {
        AssertFalse(BrowserAddressInputPolicy.TryResolveAddressInput("javascript:alert(1)", out _, out _));
        AssertFalse(BrowserAddressInputPolicy.TryResolveAddressInput("data:text/html,hello", out _, out _));
        AssertFalse(BrowserAddressInputPolicy.TryResolveAddressInput("actro://about:history", out _, out _));
        AssertFalse(BrowserAddressInputPolicy.TryResolveAddressInput("https://actro//about:history", out _, out _));
        AssertTrue(BrowserAddressInputPolicy.TryResolveAddressInput("dev.example:8080", out var hostPort, out _));
        AssertEqual("https://dev.example:8080/", hostPort);
        AssertFalse(BrowserAddressInputPolicy.TryResolveAddressInput(" ", out _, out _));
        return Task.CompletedTask;
    }),
    ("formats browser navigation error status", () =>
    {
        AssertEqual("Navigation failed: Timeout", BrowserNavigationErrorPolicy.FormatStatus(" Timeout "));
        AssertEqual("Navigation failed", BrowserNavigationErrorPolicy.FormatStatus(" "));
        return Task.CompletedTask;
    }),
    ("suppresses error documents for superseded navigations", () =>
    {
        // Chrome behavior: aborted or canceled navigations (superseded by
        // a newer one, stopped, or blocked) keep the current document.
        AssertFalse(BrowserNavigationErrorPolicy.ShouldShowErrorDocument("ConnectionAborted"));
        AssertFalse(BrowserNavigationErrorPolicy.ShouldShowErrorDocument("OperationCanceled"));
        AssertFalse(BrowserNavigationErrorPolicy.ShouldShowErrorDocument(" connectionaborted "));

        AssertTrue(BrowserNavigationErrorPolicy.ShouldShowErrorDocument("HostNameNotResolved"));
        AssertTrue(BrowserNavigationErrorPolicy.ShouldShowErrorDocument("Timeout"));
        AssertTrue(BrowserNavigationErrorPolicy.ShouldShowErrorDocument(null));
        AssertTrue(BrowserNavigationErrorPolicy.ShouldShowErrorDocument(""));
        return Task.CompletedTask;
    }),
    ("builds safe browser navigation error document", () =>
    {
        var document = BrowserNavigationErrorPolicy.BuildErrorDocument(
            "https://example.com/?q=<x>",
            "NameNotResolved<script>");

        AssertTrue(document.Contains("https://example.com/?q=&lt;x&gt;", StringComparison.Ordinal));
        AssertTrue(document.Contains("NameNotResolved&lt;script&gt;", StringComparison.Ordinal));
        AssertFalse(document.Contains("NameNotResolved<script>", StringComparison.Ordinal));
        return Task.CompletedTask;
    }),
    ("renders typed ACTR failures with the shared user-facing copy", () =>
    {
        var failure = new ActrOpenException(ActrOpenFailure.SignatureInvalid, "Internal signature detail");
        var code = ActrOpenFailure.Classify(new IOException("Wrapper detail", failure));
        var document = BrowserActrErrorPolicy.BuildErrorDocument(code);
        AssertTrue(document.Contains("Actrium blocked this application", StringComparison.Ordinal));
        AssertTrue(document.Contains("The application package could not be verified.", StringComparison.Ordinal));
        AssertTrue(document.Contains("PACKAGE_SIGNATURE_INVALID", StringComparison.Ordinal));
        AssertFalse(document.Contains("Internal signature detail", StringComparison.Ordinal));
        AssertFalse(BrowserActrErrorPolicy.BuildErrorDocument("<private error>").Contains("private error", StringComparison.Ordinal));
        AssertEqual(ActrOpenFailure.PackageNotFound, ActrOpenFailure.Classify(new FileNotFoundException()));
        AssertEqual(ActrOpenFailure.DownloadFailed, ActrOpenFailure.Classify(new IOException("Wrapped", new HttpRequestException())));
        return Task.CompletedTask;
    }),
    ("keeps reusable ACTR addresses for retry and excludes terminal failures from session restore", () =>
    {
        const string address = "actr://realm.example/echo?mode=test";
        AssertEqual(address, ActrOpenFailure.SafeAddress(address + "&args=ri_private"));
        AssertEqual("", ActrOpenFailure.SafeAddress("ri_secret"));
        AssertEqual("", ActrOpenFailure.SafeAddress("actr://user:secret@realm.example/echo"));
        AssertTrue(ActrOpenFailure.ShouldRestoreSession(ActrOpenFailure.DownloadFailed));
        AssertFalse(ActrOpenFailure.ShouldRestoreSession(ActrOpenFailure.InvalidLink));
        AssertFalse(ActrOpenFailure.ShouldRestoreSession(ActrOpenFailure.RealmRetired));
        AssertFalse(ActrOpenFailure.ShouldRestoreSession(ActrOpenFailure.InstanceNotFound));
        AssertFalse(ActrOpenFailure.ShouldReplaceRunningApp(sameAddress: true, ActrOpenFailure.DownloadFailed));
        AssertTrue(ActrOpenFailure.ShouldReplaceRunningApp(sameAddress: true, ActrOpenFailure.RealmRetired));
        return Task.CompletedTask;
    }),
    ("labels native script dialogs with the requesting origin only", () =>
    {
        AssertEqual("https://example.com:8443", BrowserScriptDialogPolicy.GetTitle("https://user:password@example.com:8443/path?secret=token"));
        AssertEqual("Local file", BrowserScriptDialogPolicy.GetTitle("file:///C:/private/fixture.html"));
        AssertEqual("Web page", BrowserScriptDialogPolicy.GetTitle("data:text/html,secret"));
        return Task.CompletedTask;
    }),
    ("builds the Start Page from favorites and recent visits", () =>
    {
        var page = BrowserStartPagePolicy.Create(
            [new BrowserBookmarkItemSnapshot("Favorite <site>", "https://favorite.example/?x=1&y=2", 0)],
            [
                new BrowserHistoryItemSnapshot("Recently opened", "https://recent.example/", 0, 1),
                new BrowserHistoryItemSnapshot("Local Guest", "file:///C:/fixture/Guest.actr", 0, 1),
                new BrowserHistoryItemSnapshot("Realm Guest", "actr://realm.example/echo?args=private", 0, 1),
                new BrowserHistoryItemSnapshot("System page", "about:history", 0, 1),
                new BrowserHistoryItemSnapshot("Unsafe", "javascript:alert(1)", 0, 1)
            ]);

        AssertEqual("New Tab", BrowserStartPagePolicy.Title);
        AssertEqual("Favorite <site>", page.Favorites.Single().Title);
        AssertEqual("https://favorite.example/?x=1&y=2", page.Favorites.Single().Address);
        AssertEqual(3, page.Recent.Count);
        AssertEqual("Recently opened", page.Recent[0].Label);
        AssertEqual("file:///C:/fixture/Guest.actr", page.Recent[1].Address);
        AssertEqual("actr://realm.example/echo", page.Recent[2].Address);
        return Task.CompletedTask;
    }),
    ("caps Start Page favorites and recent visits and leaves empty sections out", () =>
    {
        var empty = BrowserStartPagePolicy.Create([], []);
        AssertTrue(empty.IsEmpty);
        var paths = Enumerable.Range(0, 20).Select(i => $"https://example.org/{i}").ToArray();
        var page = BrowserStartPagePolicy.Create(
            paths.Select(address => new BrowserBookmarkItemSnapshot("Favorite", address, 0)).ToArray(),
            paths.Select(address => new BrowserHistoryItemSnapshot("Recent", address, 0, 1)).ToArray());

        AssertFalse(page.IsEmpty);
        AssertEqual(16, page.Favorites.Count);
        AssertEqual(10, page.Recent.Count);
        return Task.CompletedTask;
    }),
    ("formats browser process failures", () =>
    {
        AssertEqual(
            "WebView2 process failed: RenderProcessExited",
            BrowserProcessFailurePolicy.FormatStatus(" RenderProcessExited "));
        AssertEqual(
            "WebView2 process failed: Unknown",
            BrowserProcessFailurePolicy.FormatStatus(" "));
        AssertEqual(
            "WebView2 process failed: RenderProcessExited. Reloading tab...",
            BrowserProcessFailurePolicy.FormatRecoveryStatus("RenderProcessExited"));
        AssertEqual(
            "WebView2 recovery failed: RenderProcessExited",
            BrowserProcessFailurePolicy.FormatRecoveryFailedStatus("RenderProcessExited"));
        return Task.CompletedTask;
    }),
    ("classifies recoverable browser process failures", () =>
    {
        AssertTrue(BrowserProcessFailurePolicy.ShouldReloadTab("RenderProcessExited"));
        AssertTrue(BrowserProcessFailurePolicy.ShouldReloadTab("RenderProcessUnresponsive"));
        AssertTrue(BrowserProcessFailurePolicy.ShouldReloadTab("FrameRenderProcessExited"));
        AssertFalse(BrowserProcessFailurePolicy.ShouldReloadTab("BrowserProcessExited"));
        AssertFalse(BrowserProcessFailurePolicy.ShouldReloadTab(""));
        return Task.CompletedTask;
    }),
    ("blocks common browser ad and tracker resources", () =>
    {
        AssertTrue(BrowserContentBlockingPolicy.ShouldBlock(
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            "Script"));
        AssertTrue(BrowserContentBlockingPolicy.ShouldBlock(
            "https://cdn.example.com/ads/banner.js",
            "Image"));
        AssertTrue(BrowserContentBlockingPolicy.ShouldBlock(
            "https://metrics.example.com/pixel/collect.gif",
            "Image"));
        AssertFalse(BrowserContentBlockingPolicy.ShouldBlock(
            "https://ads.example.com/",
            "Document"));
        AssertFalse(BrowserContentBlockingPolicy.ShouldBlock(
            "https://notdoubleclick.net/script.js",
            "Script"));
        AssertFalse(BrowserContentBlockingPolicy.ShouldBlock(
            "http://localhost:5173/ads/dev.js",
            "Script"));
        AssertFalse(BrowserContentBlockingPolicy.ShouldBlock(
            "file:///C:/Actrium/ads/banner.js",
            "Image"));
        return Task.CompletedTask;
    }),
    ("formats browser content blocking state", () =>
    {
        AssertEqual("Content blocking enabled", BrowserContentBlockingPolicy.FormatToggleStatus(true));
        AssertEqual("Content blocking disabled", BrowserContentBlockingPolicy.FormatToggleStatus(false));
        return Task.CompletedTask;
    }),
    ("persists browser content blocking settings", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserContentBlockingStore(filePath);

        AssertTrue(store.Load().IsEnabled);
        store.Save(store.CreateSnapshot(false));

        var restored = store.Load();
        AssertFalse(restored.IsEnabled);
        AssertEqual(1, restored.Version);
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("ignores corrupt browser content blocking settings", () =>
    {
        var filePath = CreateTempPath();
        File.WriteAllText(filePath, "{not-json");
        var store = new BrowserContentBlockingStore(filePath);

        AssertTrue(store.Load().IsEnabled);
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("builds browser search engine urls", () =>
    {
        AssertEqual(BrowserSearchEnginePolicy.DefaultEngineId, BrowserSearchEnginePolicy.NormalizeEngineId("missing"));
        AssertEqual("duckduckgo", BrowserSearchEnginePolicy.NormalizeEngineId(" DuckDuckGo "));
        AssertEqual(
            "https://duckduckgo.com/?q=actrium%20browser",
            BrowserSearchEnginePolicy.BuildSearchUrl("actrium browser", "duckduckgo"));
        AssertTrue(BrowserSearchEnginePolicy.TryGetEngine("bing", out var engine));
        AssertEqual("Bing", engine.DisplayName);
        return Task.CompletedTask;
    }),
    ("persists browser search settings", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserSearchSettingsStore(filePath);

        AssertEqual(BrowserSearchEnginePolicy.DefaultEngineId, store.Load().SearchEngineId);
        store.Save(store.CreateSnapshot("bing"));

        var restored = store.Load();
        AssertEqual("bing", restored.SearchEngineId);
        AssertEqual(1, restored.Version);
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("ignores corrupt browser search settings", () =>
    {
        var filePath = CreateTempPath();
        File.WriteAllText(filePath, "{not-json");
        var store = new BrowserSearchSettingsStore(filePath);

        AssertEqual(BrowserSearchEnginePolicy.DefaultEngineId, store.Load().SearchEngineId);
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("persists browser startup settings", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserStartupSettingsStore(filePath);

        AssertTrue(store.Load().RestorePreviousSession);
        store.Save(store.CreateSnapshot(false));

        var restored = store.Load();
        AssertFalse(restored.RestorePreviousSession);
        AssertEqual(1, restored.Version);
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("ignores corrupt browser startup settings", () =>
    {
        var filePath = CreateTempPath();
        File.WriteAllText(filePath, "{not-json");
        var store = new BrowserStartupSettingsStore(filePath);

        AssertTrue(store.Load().RestorePreviousSession);
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("suggests download file name from result path", () =>
    {
        var fileName = BrowserDownloadPolicy.GetSuggestedFileName(
            @"C:\Users\leo\Downloads\report.pdf",
            "https://example.com/fallback.txt");

        AssertEqual("report.pdf", fileName);
        return Task.CompletedTask;
    }),
    ("suggests download file name from uri", () =>
    {
        var fileName = BrowserDownloadPolicy.GetSuggestedFileName(
            null,
            "https://example.com/files/report%20final.pdf?token=1");

        AssertEqual("report final.pdf", fileName);
        return Task.CompletedTask;
    }),
    ("sanitizes Windows download file names", () =>
    {
        AssertEqual("bad_name_.txt", BrowserDownloadPolicy.SanitizeFileName("bad:name?.txt"));
        AssertEqual(BrowserDownloadPolicy.FallbackFileName, BrowserDownloadPolicy.SanitizeFileName("..."));
        AssertEqual(BrowserDownloadPolicy.FallbackFileName, BrowserDownloadPolicy.SanitizeFileName(""));
        return Task.CompletedTask;
    }),
    ("formats download progress", () =>
    {
        AssertEqual("50% (512 B of 1.0 KB)", BrowserDownloadPolicy.FormatProgress(512, 1024));
        AssertEqual("1.5 KB", BrowserDownloadPolicy.FormatProgress(1536, -1));
        return Task.CompletedTask;
    }),
    ("resolves Windows downloads folder", () =>
    {
        var userProfile = Path.Combine("C:", "Users", "leo");
        var downloads = Path.Combine(userProfile, "Downloads");

        AssertEqual(downloads, BrowserDownloadPolicy.ResolveDownloadsDirectory(
            userProfile,
            path => path == downloads));
        AssertEqual(userProfile, BrowserDownloadPolicy.ResolveDownloadsDirectory(
            userProfile,
            _ => false));
        AssertEqual(string.Empty, BrowserDownloadPolicy.ResolveDownloadsDirectory(
            " ",
            _ => true));
        return Task.CompletedTask;
    }),
    ("describes opening downloads folder", () =>
    {
        AssertEqual("Opened Downloads folder", BrowserDownloadPolicy.OpenDownloadsFolderStatus);
        AssertEqual("Open Downloads folder failed", BrowserDownloadPolicy.OpenDownloadsFolderFailedStatus);
        return Task.CompletedTask;
    }),
    ("detects available completed download files", () =>
    {
        var filePath = Path.Combine("C:", "Users", "leo", "Downloads", "report.pdf");

        AssertTrue(BrowserDownloadPolicy.TryGetAvailableDownloadFile(
            filePath,
            path => path == filePath,
            out var availableFilePath));
        AssertEqual(filePath, availableFilePath);
        AssertFalse(BrowserDownloadPolicy.TryGetAvailableDownloadFile(
            filePath,
            _ => false,
            out _));
        AssertFalse(BrowserDownloadPolicy.TryGetAvailableDownloadFile(
            " ",
            _ => true,
            out _));
        return Task.CompletedTask;
    }),
    ("formats completed download actions", () =>
    {
        AssertEqual("No completed download yet", BrowserDownloadPolicy.FormatUnavailableDownloadStatus(null));
        AssertEqual("Last download is not available", BrowserDownloadPolicy.FormatUnavailableDownloadStatus("C:\\Downloads\\missing.pdf"));
        AssertEqual("Opened last download", BrowserDownloadPolicy.OpenedLastDownloadStatus);
        AssertEqual("Open last download failed", BrowserDownloadPolicy.OpenLastDownloadFailedStatus);
        AssertEqual("Shown last download in folder", BrowserDownloadPolicy.RevealedLastDownloadStatus);
        AssertEqual("Show last download in folder failed", BrowserDownloadPolicy.RevealLastDownloadFailedStatus);
        return Task.CompletedTask;
    }),
    ("builds explorer select arguments", () =>
    {
        AssertEqual(
            "/select,\"C:\\Downloads\\report.pdf\"",
            BrowserDownloadPolicy.BuildExplorerSelectArguments("C:\\Downloads\\report.pdf"));
        AssertEqual(
            "/select,\"C:\\Downloads\\badname.pdf\"",
            BrowserDownloadPolicy.BuildExplorerSelectArguments("C:\\Downloads\\bad\"name.pdf"));
        return Task.CompletedTask;
    }),
    ("suggests PDF file names", () =>
    {
        AssertEqual("Example Docs.pdf", BrowserPdfPolicy.GetSuggestedFileName("Example Docs", "https://example.com/docs"));
        AssertEqual("report.pdf", BrowserPdfPolicy.GetSuggestedFileName("report.pdf", "https://example.com/report"));
        AssertEqual("file_name.pdf", BrowserPdfPolicy.GetSuggestedFileName("file:name", null));
        AssertEqual("page.html.pdf", BrowserPdfPolicy.GetSuggestedFileName("New Tab", "https://example.com/page.html"));
        AssertEqual(BrowserPdfPolicy.DefaultPdfFileName, BrowserPdfPolicy.GetSuggestedFileName("New Tab", null));
        return Task.CompletedTask;
    }),
    ("formats PDF save status", () =>
    {
        AssertEqual("Saved page.pdf", BrowserPdfPolicy.FormatSaveStatus(true, Path.Combine("C:", "Actrium", "page.pdf")));
        AssertEqual("Save as PDF failed", BrowserPdfPolicy.FormatSaveStatus(false, "page.pdf"));
        return Task.CompletedTask;
    }),
    ("describes browsing data clearing", () =>
    {
        AssertEqual("Clear browsing data?", BrowserBrowsingDataPolicy.ConfirmationTitle);
        AssertTrue(BrowserBrowsingDataPolicy.ConfirmationMessage.Contains("cookies", StringComparison.OrdinalIgnoreCase));
        AssertTrue(BrowserBrowsingDataPolicy.ConfirmationMessage.Contains("cache", StringComparison.OrdinalIgnoreCase));
        AssertEqual("Clearing browsing data...", BrowserBrowsingDataPolicy.ClearingStatus);
        AssertEqual("Browsing data cleared", BrowserBrowsingDataPolicy.ClearedStatus);
        AssertEqual("Clear browsing data failed", BrowserBrowsingDataPolicy.FailedStatus);
        return Task.CompletedTask;
    }),
    ("normalizes browser zoom factors", () =>
    {
        AssertEqual(BrowserZoomPolicy.DefaultZoomFactor, BrowserZoomPolicy.Normalize(double.NaN));
        AssertEqual(BrowserZoomPolicy.MinimumZoomFactor, BrowserZoomPolicy.Normalize(0.01));
        AssertEqual(BrowserZoomPolicy.MaximumZoomFactor, BrowserZoomPolicy.Normalize(9.0));
        AssertEqual(1.23, BrowserZoomPolicy.Normalize(1.234));
        return Task.CompletedTask;
    }),
    ("steps browser zoom factors", () =>
    {
        AssertEqual(1.1, BrowserZoomPolicy.ZoomIn(1.0));
        AssertEqual(0.9, BrowserZoomPolicy.ZoomOut(1.0));
        AssertEqual(BrowserZoomPolicy.MaximumZoomFactor, BrowserZoomPolicy.ZoomIn(5.0));
        AssertEqual(BrowserZoomPolicy.MinimumZoomFactor, BrowserZoomPolicy.ZoomOut(0.25));
        return Task.CompletedTask;
    }),
    ("reports browser zoom command availability", () =>
    {
        AssertTrue(BrowserZoomPolicy.CanZoomIn(1.0));
        AssertTrue(BrowserZoomPolicy.CanZoomOut(1.0));
        AssertFalse(BrowserZoomPolicy.CanZoomIn(BrowserZoomPolicy.MaximumZoomFactor));
        AssertFalse(BrowserZoomPolicy.CanZoomOut(BrowserZoomPolicy.MinimumZoomFactor));
        AssertFalse(BrowserZoomPolicy.CanReset(BrowserZoomPolicy.DefaultZoomFactor));
        AssertTrue(BrowserZoomPolicy.CanReset(1.25));
        return Task.CompletedTask;
    }),
    ("formats browser zoom percentage", () =>
    {
        AssertEqual("100%", BrowserZoomPolicy.FormatZoom(1.0));
        AssertEqual("125%", BrowserZoomPolicy.FormatZoom(1.25));
        return Task.CompletedTask;
    }),
    ("normalizes copyable page addresses", () =>
    {
        AssertTrue(BrowserPageActionPolicy.TryGetCopyableAddress(NavigationPolicy.HomeAddress, out var homeAddress));
        AssertEqual(NavigationPolicy.HomeAddress, homeAddress);

        AssertTrue(BrowserPageActionPolicy.TryGetCopyableAddress(NavigationPolicy.HistoryAddress, out var historyAddress));
        AssertEqual(NavigationPolicy.HistoryAddress, historyAddress);

        AssertTrue(BrowserPageActionPolicy.TryGetCopyableAddress(NavigationPolicy.BookmarksAddress, out var bookmarksAddress));
        AssertEqual(NavigationPolicy.BookmarksAddress, bookmarksAddress);

        AssertTrue(BrowserPageActionPolicy.TryGetCopyableAddress("example.com/docs", out var webAddress));
        AssertEqual("https://example.com/docs", webAddress);

        AssertFalse(BrowserPageActionPolicy.TryGetCopyableAddress("javascript:alert(1)", out _));
        AssertFalse(BrowserPageActionPolicy.TryGetCopyableAddress(" ", out _));
        return Task.CompletedTask;
    }),
    ("allows only shell-safe external page addresses", () =>
    {
        AssertTrue(BrowserPageActionPolicy.TryGetExternalAddress("https://example.com/docs", out var webAddress));
        AssertEqual("https://example.com/docs", webAddress);

        AssertTrue(BrowserPageActionPolicy.TryGetExternalAddress("example.com", out var normalizedWebAddress));
        AssertEqual("https://example.com/", normalizedWebAddress);

        AssertTrue(BrowserPageActionPolicy.TryGetExternalAddress("file:///C:/Actrium/index.html", out var fileAddress));
        AssertTrue(fileAddress.StartsWith("file:///", StringComparison.Ordinal));

        AssertFalse(BrowserPageActionPolicy.TryGetExternalAddress(NavigationPolicy.HomeAddress, out _));
        AssertFalse(BrowserPageActionPolicy.TryGetExternalAddress(NavigationPolicy.HistoryAddress, out _));
        AssertFalse(BrowserPageActionPolicy.TryGetExternalAddress(NavigationPolicy.BookmarksAddress, out _));
        AssertFalse(BrowserPageActionPolicy.TryGetExternalAddress("about:blank", out _));
        AssertFalse(BrowserPageActionPolicy.TryGetExternalAddress("javascript:alert(1)", out _));
        return Task.CompletedTask;
    }),
    ("builds browser find script", () =>
    {
        AssertEqual(
            "window.find(\"alpha\", false, false, true, false, true, false);",
            BrowserFindPolicy.BuildWindowFindScript("alpha", forward: true));
        AssertEqual(
            "window.find(\"alpha\", false, true, true, false, true, false);",
            BrowserFindPolicy.BuildWindowFindScript("alpha", forward: false));
        return Task.CompletedTask;
    }),
    ("escapes browser find query script", () =>
    {
        var script = BrowserFindPolicy.BuildWindowFindScript("a\";alert(1)//", forward: true);

        AssertTrue(script.StartsWith("window.find(", StringComparison.Ordinal));
        AssertTrue(script.EndsWith(", false, false, true, false, true, false);", StringComparison.Ordinal));
        AssertFalse(script.Contains("\";alert(1)//", StringComparison.Ordinal));
        return Task.CompletedTask;
    }),
    ("parses browser find result", () =>
    {
        AssertTrue(BrowserFindPolicy.IsFoundResult(" true "));
        AssertFalse(BrowserFindPolicy.IsFoundResult("false"));
        return Task.CompletedTask;
    }),
    ("describes browser permissions", () =>
    {
        AssertEqual("microphone", BrowserPermissionPolicy.DescribePermission("Microphone"));
        AssertEqual("file read/write access", BrowserPermissionPolicy.DescribePermission("FileReadWrite"));
        AssertEqual("custom feature", BrowserPermissionPolicy.DescribePermission("CustomFeature"));
        AssertEqual("a browser permission", BrowserPermissionPolicy.DescribePermission(""));
        return Task.CompletedTask;
    }),
    ("describes browser permission origins", () =>
    {
        AssertEqual("https://example.com", BrowserPermissionPolicy.DescribeOrigin("https://example.com/path"));
        AssertEqual("https://example.com:8443", BrowserPermissionPolicy.DescribeOrigin("https://example.com:8443/path"));
        AssertEqual("A local file", BrowserPermissionPolicy.DescribeOrigin("file:///C:/Actrium/index.html"));
        AssertEqual("This page", BrowserPermissionPolicy.DescribeOrigin("not a uri"));
        return Task.CompletedTask;
    }),
    ("builds browser permission prompt", () =>
    {
        var prompt = BrowserPermissionPolicy.BuildPrompt("Camera", "https://example.com/app");

        AssertEqual("Allow camera?", prompt.Title);
        AssertEqual("https://example.com wants to use camera.", prompt.Message);
        AssertEqual("camera", prompt.PermissionLabel);
        AssertEqual("https://example.com", prompt.Origin);
        return Task.CompletedTask;
    }),
    ("parses startup url", () =>
    {
        var options = WindowsStartupOptions.FromArgs(["--url", "https://example.com"]);
        AssertEqual("https://example.com", options.InitialUrl);
        AssertEqual(1, options.InitialAddresses.Count);
        AssertEqual("https://example.com", options.InitialAddresses[0]);
        AssertFalse(options.IsPrivate);
        return Task.CompletedTask;
    }),
    ("parses positional startup address", () =>
    {
        var options = WindowsStartupOptions.FromArgs(["https://example.com/from-shell"]);

        AssertEqual("https://example.com/from-shell", options.InitialUrl);
        AssertEqual(1, options.InitialAddresses.Count);
        AssertEqual("https://example.com/from-shell", options.InitialAddresses[0]);
        return Task.CompletedTask;
    }),
    ("parses multiple startup addresses", () =>
    {
        var options = WindowsStartupOptions.FromArgs([
            "--url",
            "https://example.com/one",
            "C:\\Actrium\\two.html",
            "--url",
            "https://example.com/three",
        ]);

        AssertEqual(3, options.InitialAddresses.Count);
        AssertEqual("https://example.com/one", options.InitialAddresses[0]);
        AssertEqual("C:\\Actrium\\two.html", options.InitialAddresses[1]);
        AssertEqual("https://example.com/three", options.InitialAddresses[2]);
        return Task.CompletedTask;
    }),
    ("parses private startup mode", () =>
    {
        var privateOptions = WindowsStartupOptions.FromArgs(["--private"]);
        var incognitoOptions = WindowsStartupOptions.FromArgs(["--incognito"]);
        var privateWindowOptions = WindowsStartupOptions.FromArgs(["--private-window"]);

        AssertTrue(privateOptions.IsPrivate);
        AssertTrue(incognitoOptions.IsPrivate);
        AssertTrue(privateWindowOptions.IsPrivate);
        AssertEqual(null, privateOptions.InitialUrl);
        return Task.CompletedTask;
    }),
    ("parses private startup url", () =>
    {
        var options = WindowsStartupOptions.FromArgs(["--private", "--url", "https://example.com/private"]);

        AssertTrue(options.IsPrivate);
        AssertEqual("https://example.com/private", options.InitialUrl);
        AssertEqual(1, options.InitialAddresses.Count);
        return Task.CompletedTask;
    }),
    ("ignores incomplete startup url option", () =>
    {
        var options = WindowsStartupOptions.FromArgs(["--url"]);
        AssertEqual(null, options.InitialUrl);
        AssertFalse(options.IsPrivate);
        return Task.CompletedTask;
    }),
    ("parses user data root startup option", () =>
    {
        var options = WindowsStartupOptions.FromArgs(
            ["--user-data-root", "/srv/actrium/instance-b", "https://example.com/"]);
        AssertEqual("/srv/actrium/instance-b", options.UserDataRoot);
        // The root value is not swallowed as a positional address.
        AssertEqual("https://example.com/", options.InitialUrl);
        AssertEqual(1, options.InitialAddresses.Count);

        // Absent by default, and an incomplete option is ignored.
        AssertEqual(null, WindowsStartupOptions.FromArgs(["https://example.com/"]).UserDataRoot);
        AssertEqual(null, WindowsStartupOptions.FromArgs(["--user-data-root"]).UserDataRoot);
        return Task.CompletedTask;
    }),
    ("builds Windows app data root", () =>
    {
        var root = WindowsAppPaths.GetLocalAppDataRoot();
        AssertTrue(root.EndsWith(Path.Combine("Actrium", "Actro", "Windows"), StringComparison.OrdinalIgnoreCase));
        return Task.CompletedTask;
    }),
    ("honors the user data root environment override", () =>
    {
        var original = Environment.GetEnvironmentVariable(
            WindowsAppPaths.UserDataRootEnvironmentVariable);
        try
        {
            // An absolute override replaces the whole root verbatim (no
            // Actrium/Actro/Windows suffix), so concurrent instances keep
            // fully independent state trees.
            var overrideRoot = CreateTempDirectoryPath();
            Environment.SetEnvironmentVariable(
                WindowsAppPaths.UserDataRootEnvironmentVariable, overrideRoot);
            AssertEqual(overrideRoot, WindowsAppPaths.GetLocalAppDataRoot());
            // Callers that need isolation compose their own subfolder on top,
            // so WebView2 profiles still nest under the override root.
            AssertEqual(
                Path.Combine(overrideRoot, BrowserProfilePolicy.UserDataFolderName),
                BrowserProfilePolicy.GetDefaultUserDataFolder());

            // Blank overrides fall back to the standard per-user root.
            Environment.SetEnvironmentVariable(
                WindowsAppPaths.UserDataRootEnvironmentVariable, "   ");
            AssertTrue(WindowsAppPaths.GetLocalAppDataRoot().EndsWith(
                Path.Combine("Actrium", "Actro", "Windows"), StringComparison.OrdinalIgnoreCase));

            // A relative override would silently split state across instances:
            // it must fail loudly instead of resolving against the CWD.
            Environment.SetEnvironmentVariable(
                WindowsAppPaths.UserDataRootEnvironmentVariable, "relative/actrium-root");
            var threw = false;
            try
            {
                WindowsAppPaths.GetLocalAppDataRoot();
            }
            catch (InvalidOperationException)
            {
                threw = true;
            }

            AssertTrue(threw);
        }
        finally
        {
            Environment.SetEnvironmentVariable(
                WindowsAppPaths.UserDataRootEnvironmentVariable, original);
        }

        return Task.CompletedTask;
    }),
    ("builds WebView2 profile folder", () =>
    {
        var userDataFolder = BrowserProfilePolicy.GetDefaultUserDataFolder();
        AssertTrue(userDataFolder.EndsWith(
            Path.Combine("Actrium", "Actro", "Windows", BrowserProfilePolicy.UserDataFolderName),
            StringComparison.OrdinalIgnoreCase));
        return Task.CompletedTask;
    }),
    ("builds private WebView2 profile folder", () =>
    {
        var windowId = Guid.Parse("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
        var userDataFolder = BrowserProfilePolicy.GetPrivateUserDataFolder(windowId);

        AssertTrue(userDataFolder.EndsWith(
            Path.Combine(
                "Actrium",
                "Actro",
                "Windows",
                BrowserProfilePolicy.PrivateUserDataParentFolderName,
                "aaaaaaaabbbbccccddddeeeeeeeeeeee"),
            StringComparison.OrdinalIgnoreCase));
        return Task.CompletedTask;
    }),
    ("ensures WebView2 profile folder", () =>
    {
        var userDataFolder = CreateTempDirectoryPath();
        AssertFalse(Directory.Exists(userDataFolder));
        AssertEqual(userDataFolder, BrowserProfilePolicy.EnsureUserDataFolder(userDataFolder));
        AssertTrue(Directory.Exists(userDataFolder));

        try
        {
            BrowserProfilePolicy.EnsureUserDataFolder(" ");
            throw new InvalidOperationException("Expected empty profile folders to be rejected.");
        }
        catch (ArgumentException)
        {
        }

        Directory.Delete(userDataFolder);
        return Task.CompletedTask;
    }),
    ("deletes WebView2 profile folder best effort", () =>
    {
        var userDataFolder = CreateTempDirectoryPath();
        BrowserProfilePolicy.EnsureUserDataFolder(userDataFolder);
        File.WriteAllText(Path.Combine(userDataFolder, "marker.txt"), "private profile");

        AssertTrue(BrowserProfilePolicy.TryDeleteUserDataFolder(userDataFolder));
        AssertFalse(Directory.Exists(userDataFolder));
        AssertFalse(BrowserProfilePolicy.TryDeleteUserDataFolder(userDataFolder));
        return Task.CompletedTask;
    }),
    ("round trips browser session snapshots", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserSessionStore(filePath);
        var snapshot = new BrowserSessionSnapshot(
            1,
            1,
            [
                new BrowserSessionTabSnapshot("Home", NavigationPolicy.HomeAddress),
                new BrowserSessionTabSnapshot("Docs", "https://example.com/docs", "tab-docs"),
            ]);

        store.Save(snapshot);
        var restored = store.Load();

        AssertEqual(1, restored?.ActiveTabIndex);
        AssertEqual(2, restored?.Tabs.Count);
        AssertEqual(NavigationPolicy.HomeAddress, restored?.Tabs[0].Address);
        AssertEqual("tab-docs", restored?.Tabs[1].Id);
        AssertEqual("https://example.com/docs", restored?.Tabs[1].Address);
        AssertFalse(File.Exists(filePath));
        AssertTrue(File.Exists(BrowserStorageDatabase.GetDatabasePathForLegacyFile(filePath)));
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("ignores corrupt browser session files", () =>
    {
        var filePath = CreateTempPath();
        File.WriteAllText(filePath, "{not-json");
        var store = new BrowserSessionStore(filePath);

        AssertEqual(null, store.Load());
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("migrates legacy browser session json to sqlite", () =>
    {
        var filePath = CreateTempPath();
        var legacySnapshot = new BrowserSessionSnapshot(
            1,
            1,
            [
                new BrowserSessionTabSnapshot("Home", NavigationPolicy.HomeAddress),
                new BrowserSessionTabSnapshot("Docs", "https://example.com/docs"),
            ]);
        File.WriteAllText(filePath, JsonSerializer.Serialize(legacySnapshot));
        var store = new BrowserSessionStore(filePath);

        var restored = store.Load();

        AssertEqual(1, restored?.ActiveTabIndex);
        AssertEqual("https://example.com/docs", restored?.Tabs[1].Address);
        AssertTrue(File.Exists(BrowserStorageDatabase.GetDatabasePathForLegacyFile(filePath)));
        store.Save(BrowserSessionSnapshot.Home());
        AssertEqual(NavigationPolicy.HomeAddress, store.Load()?.Tabs[0].Address);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("drops invalid browser session tabs", () =>
    {
        var store = new BrowserSessionStore(CreateTempPath());
        var snapshot = store.CreateSnapshot(
            [
                new BrowserSessionTabSnapshot("Bad", "javascript:alert(1)"),
                new BrowserSessionTabSnapshot("History", LegacyHistoryAddress),
                new BrowserSessionTabSnapshot("Bookmarks", LegacyBookmarksAddress),
                new BrowserSessionTabSnapshot("", "https://example.com"),
            ],
            5);

        AssertEqual(2, snapshot.ActiveTabIndex);
        AssertEqual(3, snapshot.Tabs.Count);
        AssertEqual("History", snapshot.Tabs[0].Title);
        AssertEqual("about:history", snapshot.Tabs[0].Address);
        AssertEqual("Bookmarks", snapshot.Tabs[1].Title);
        AssertEqual("about:bookmarks", snapshot.Tabs[1].Address);
        AssertEqual("New Tab", snapshot.Tabs[2].Title);
        AssertEqual("https://example.com/", snapshot.Tabs[2].Address);
        return Task.CompletedTask;
    }),
    ("adopts rust session snapshot normalization verbatim", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserSessionStore(filePath);
        var longTitle = new string('t', 200);
        var snapshot = store.CreateSnapshot(
            [new BrowserSessionTabSnapshot(longTitle, "https://user:secret@example.com:443/private")],
            0);

        AssertEqual(1, snapshot.Tabs.Count);
        AssertEqual("https://example.com/private", snapshot.Tabs[0].Address);
        AssertEqual(160, snapshot.Tabs[0].Title.Length);
        AssertFalse(string.IsNullOrWhiteSpace(snapshot.Tabs[0].Id));

        var recreated = store.CreateSnapshot(
            [new BrowserSessionTabSnapshot("Other", "https://example.com/private")],
            0);
        AssertEqual(snapshot.Tabs[0].Id, recreated.Tabs[0].Id);

        store.Save(snapshot);
        var restored = store.Load();
        AssertEqual("https://example.com/private", restored?.Tabs[0].Address);
        AssertEqual(snapshot.Tabs[0].Id, restored?.Tabs[0].Id);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("strips credentials from persisted history and bookmark snapshots", () =>
    {
        var historyPath = CreateTempPath();
        var historyStore = new BrowserHistoryStore(historyPath);
        historyStore.Save(new BrowserHistorySnapshot(
            1,
            [new BrowserHistoryItemSnapshot("Private", "https://user:secret@example.com/private", 100, 1)]));
        var restoredHistory = historyStore.Load();
        AssertEqual(1, restoredHistory.Items.Count);
        AssertEqual("https://example.com/private", restoredHistory.Items[0].Address);
        DeleteBrowserStoreFiles(historyPath);

        var bookmarkPath = CreateTempPath();
        var bookmarkStore = new BrowserBookmarkStore(bookmarkPath);
        bookmarkStore.Save(new BrowserBookmarkSnapshot(
            1,
            [new BrowserBookmarkItemSnapshot("Private", "https://user:secret@example.com/private", 100)]));
        var restoredBookmarks = bookmarkStore.Load();
        AssertEqual(1, restoredBookmarks.Items.Count);
        AssertEqual("https://example.com/private", restoredBookmarks.Items[0].Address);
        DeleteBrowserStoreFiles(bookmarkPath);
        return Task.CompletedTask;
    }),
    ("keeps web bookmark paths, queries and fragments case-sensitive across upgrades", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            var store = new BrowserBookmarkStore(filePath);
            var now = DateTimeOffset.FromUnixTimeSeconds(100);
            const string original = "https://example.com/Doc?q=abc#part";
            AssertTrue(store.AddOrUpdate("Original", original, now));
            AssertTrue(store.ContainsAddress("HTTPS://EXAMPLE.COM:443/Doc?q=abc#part"));

            var path = BrowserStorageDatabase.GetDatabasePathForLegacyFile(filePath);
            var hash = SHA256.HashData(System.Text.Encoding.UTF8.GetBytes(original.ToLowerInvariant()));
            var legacyId = $"bookmark-{Convert.ToHexString(hash).ToLowerInvariant()}";
            using (var connection = OpenSqlite(path))
            using (var command = connection.CreateCommand())
            {
                command.CommandText = "UPDATE browser_bookmarks SET id = $id WHERE address = $address";
                command.Parameters.AddWithValue("$id", legacyId);
                command.Parameters.AddWithValue("$address", original);
                AssertEqual(1, command.ExecuteNonQuery());
            }

            string[] variants = ["https://example.com/doc?q=abc#part",
                "https://example.com/Doc?q=ABC#part", "https://example.com/Doc?q=abc#Part"];
            foreach (var variant in variants)
            {
                AssertFalse(store.ContainsAddress(variant));
                AssertFalse(store.RemoveAddress(variant));
                AssertTrue(store.AddOrUpdate("Variant", variant, now));
            }
            AssertEqual(4, store.Load().Items.Count);
            foreach (var variant in variants)
                AssertTrue(store.RemoveAddress(variant));
            AssertEqual(original, store.Load().Items.Single().Address);
            AssertEqual(legacyId, QueryScalarString(path, "SELECT id FROM browser_bookmarks WHERE is_deleted = 0"));
            AssertTrue(store.RemoveAddress("HTTPS://EXAMPLE.COM:443/Doc?q=abc#part"));
            AssertFalse(store.ContainsAddress(original));
            AssertTrue(store.AddOrUpdate("Local", "file:///C:/Doc", now));
            AssertTrue(store.RemoveAddress("file:///C:/doc"));
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
    ("deleting one web history address preserves case-distinct visits", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            var store = new BrowserHistoryStore(filePath);
            var now = DateTimeOffset.FromUnixTimeSeconds(100);
            AssertTrue(store.AddVisit("First", "http://example.com/Doc", now));
            AssertTrue(store.AddVisit("Second", "http://example.com/Doc", now.AddSeconds(1)));
            AssertTrue(store.AddVisit("Other", "http://example.com/doc", now.AddSeconds(2)));
            AssertEqual(2, store.Load().Items.Count);
            AssertTrue(store.RemoveAddress("HTTP://EXAMPLE.COM:80/doc"));
            var visits = store.LoadVisits();
            AssertEqual(2, visits.Count);
            AssertTrue(visits.All(visit => visit.Id != null && visit.Address == "http://example.com/Doc"));
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
    ("records browser bookmarks", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserBookmarkStore(filePath);
        var firstBookmark = DateTimeOffset.FromUnixTimeSeconds(100);
        var secondBookmark = DateTimeOffset.FromUnixTimeSeconds(200);

        AssertTrue(BrowserBookmarkStore.CanBookmarkAddress("example.com/docs"));
        AssertFalse(BrowserBookmarkStore.CanBookmarkAddress(NavigationPolicy.HomeAddress));
        AssertTrue(store.AddOrUpdate("Example Docs", "example.com/docs", firstBookmark));
        AssertTrue(store.AddOrUpdate("Example Docs Updated", "https://example.com/docs", secondBookmark));
        AssertFalse(store.AddOrUpdate("Home", NavigationPolicy.HomeAddress, secondBookmark));
        AssertFalse(store.AddOrUpdate("Unsafe", "javascript:alert(1)", secondBookmark));

        var restored = store.Load();
        AssertEqual(1, restored.Items.Count);
        AssertEqual("Example Docs Updated", restored.Items[0].Title);
        AssertEqual("https://example.com/docs", restored.Items[0].Address);
        AssertEqual(100, restored.Items[0].CreatedAtUnixSeconds);
        AssertTrue(store.ContainsAddress("example.com/docs"));
        AssertTrue(store.RemoveAddress("https://example.com/docs"));
        AssertFalse(store.ContainsAddress("example.com/docs"));
        AssertEqual(0, store.Load().Items.Count);
        AssertFalse(File.Exists(filePath));
        AssertTrue(File.Exists(BrowserStorageDatabase.GetDatabasePathForLegacyFile(filePath)));
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("ignores corrupt browser bookmark files", () =>
    {
        var filePath = CreateTempPath();
        File.WriteAllText(filePath, "{not-json");
        var store = new BrowserBookmarkStore(filePath);

        AssertEqual(0, store.Load().Items.Count);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("migrates legacy browser bookmark json to sqlite", () =>
    {
        var filePath = CreateTempPath();
        var legacySnapshot = new BrowserBookmarkSnapshot(
            1,
            [new BrowserBookmarkItemSnapshot("Docs", "https://example.com/docs", 100)]);
        File.WriteAllText(filePath, JsonSerializer.Serialize(legacySnapshot));
        var store = new BrowserBookmarkStore(filePath);

        var restored = store.Load();

        AssertEqual(1, restored.Items.Count);
        AssertEqual("https://example.com/docs", restored.Items[0].Address);
        AssertTrue(File.Exists(BrowserStorageDatabase.GetDatabasePathForLegacyFile(filePath)));
        store.RemoveAddress("https://example.com/docs");
        AssertEqual(0, store.Load().Items.Count);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("normalizes browser bookmark snapshots", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserBookmarkStore(filePath);
        var snapshot = store.CreateSnapshot(
            [
                new BrowserBookmarkItemSnapshot("Future", "https://future.example", long.MaxValue),
                new BrowserBookmarkItemSnapshot("Past", "https://past.example", long.MinValue),
            ]);

        AssertEqual(2, snapshot.Items.Count);
        AssertEqual(253402300799, snapshot.Items[0].CreatedAtUnixSeconds);
        AssertEqual(0, snapshot.Items[1].CreatedAtUnixSeconds);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("sends safe bookmark addresses and plain text to RN", () =>
    {
        var snapshot = BrowserLibrarySnapshot.Bookmarks([
            new BrowserBookmarkItemSnapshot("Example <Docs>", "https://user:secret@example.com/?q=<x>", 100),
            new BrowserBookmarkItemSnapshot("Blocked", "javascript:alert(1)", 90),
        ]);
        var item = snapshot.Items.Single();
        AssertEqual("Example <Docs>", item.Title);
        AssertEqual(new Uri("https://example.com/?q=<x>").AbsoluteUri, item.AppUrl);
        AssertEqual(item.AppUrl, item.Id);
        return Task.CompletedTask;
    }),
#if ACTRIUM_CORE_BINDINGS
    ("stores and opens ACTR bookmarks without invite arguments", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            const string address = "actr://realm.example/k7m2q9xh";
            const string input = address + "?args=%7B%22invite%22%3A%22test-proof%22%7D#section";
            var store = new BrowserBookmarkStore(filePath);
            AssertFalse(BrowserBookmarkStore.CanBookmarkAddress("ri_test-proof"));
            AssertTrue(store.AddOrUpdate("ACTR fixture", input, DateTimeOffset.UtcNow));
            var bookmark = store.Load().Items.Single();
            AssertEqual(address, bookmark.Address);
            AssertTrue(store.ContainsAddress(input));
            var database = BrowserStorageDatabase.CreateForLegacyFile(filePath);
            AssertEqual(0, database.LoadBookmarkItems(20).Count);
            AssertFalse(database.ExportDirtySyncBatch("test-scope", "device-a").Contains(address, StringComparison.Ordinal));

            var snapshot = BrowserLibrarySnapshot.Bookmarks([bookmark with { Address = input }]);
            AssertEqual(address, snapshot.Items.Single().AppUrl);
            AssertFalse(JsonSerializer.Serialize(snapshot).Contains("test-proof", StringComparison.Ordinal));
            var startPage = BrowserStartPagePolicy.Create([bookmark], []);
            AssertEqual(address, startPage.Favorites.Single().Address);
            AssertTrue(store.RemoveAddress(address));
            AssertFalse(store.ContainsAddress(address));
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
#endif
    ("deletes individual history visits and preserves legacy history pages", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            var store = new BrowserHistoryStore(filePath);
            const string legacy = "https://legacy.example/";
            const string address = "https://example.com/docs";
            store.Save(store.CreateSnapshot([new BrowserHistoryItemSnapshot("Legacy", legacy, 99, 4)]));
            store.AddVisit("First visit", address, DateTimeOffset.FromUnixTimeSeconds(100));
            store.AddVisit("Latest visit", address, DateTimeOffset.FromUnixTimeSeconds(200));

            var visits = store.LoadVisits();
            AssertEqual(3, visits.Count);
            AssertEqual("Latest visit", visits[0].Title);
            AssertTrue(visits[0].Id is not null && visits[1].Id is not null && visits[0].Id != visits[1].Id);
            AssertEqual<string?>(null, visits[2].Id);
            AssertFalse(store.RemoveVisit(legacy, visits[0].Id!));
            AssertTrue(store.RemoveVisit(address, visits[0].Id!));
            AssertEqual("First visit", store.LoadVisits()[0].Title);
            AssertEqual(1, store.Load().Items[0].VisitCount);
            AssertTrue(store.RemoveVisit(address, visits[1].Id!));
            AssertEqual(legacy, store.LoadVisits().Single().Address);
            AssertTrue(store.RemoveAddress(legacy));
            AssertEqual(0, store.LoadVisits().Count);

            store.AddVisit("Before clear", address, DateTimeOffset.FromUnixTimeSeconds(250));
            store.Clear();
            store.AddVisit("After clear", address, DateTimeOffset.FromUnixTimeSeconds(300));
            AssertEqual("After clear", store.LoadVisits().Single().Title);
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
    ("records browser history visits", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserHistoryStore(filePath);
        var firstVisit = DateTimeOffset.FromUnixTimeSeconds(100);
        var secondVisit = DateTimeOffset.FromUnixTimeSeconds(200);

        store.AddVisit("Example Docs", "example.com/docs", firstVisit);
        store.AddVisit("Example Docs Updated", "https://example.com/docs", secondVisit);
        store.AddVisit("Home", NavigationPolicy.HomeAddress, secondVisit);
        store.AddVisit("Unsafe", "javascript:alert(1)", secondVisit);

        var restored = store.Load();
        AssertEqual(1, restored.Items.Count);
        AssertEqual("Example Docs Updated", restored.Items[0].Title);
        AssertEqual("https://example.com/docs", restored.Items[0].Address);
        AssertEqual(200, restored.Items[0].VisitedAtUnixSeconds);
        AssertEqual(2, restored.Items[0].VisitCount);
        AssertTrue(store.RemoveAddress("example.com/docs"));
        AssertEqual(0, store.Load().Items.Count);
        AssertFalse(File.Exists(filePath));
        AssertTrue(File.Exists(BrowserStorageDatabase.GetDatabasePathForLegacyFile(filePath)));
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
#if ACTRIUM_CORE_BINDINGS
    ("moves existing ACTR history and bookmarks out of shared storage before sync", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            const string app = "actr://realm.example/echo";
            const string oldDownload = "file:///C:/fixture/Previously%20Synced.actr";
            const string web = "https://example.com/";
            var database = BrowserStorageDatabase.CreateForLegacyFile(filePath);
            var bookmarkStore = new BrowserBookmarkStore(database, filePath);
            AssertTrue(bookmarkStore.AddOrUpdate("Local Guest", app, DateTimeOffset.FromUnixTimeSeconds(100)));
            var history = new BrowserHistoryItemSnapshot("Existing Guest", app, 200, 1);
            database.UpsertHistoryItem(history);
            database.InsertHistoryVisit(history);
            database.SaveBookmarkSnapshot(new BrowserBookmarkSnapshot(1,
                [new("Old copy", app, 150), new("Previously synced Guest", oldDownload, 120), new("Web", web, 50)]));

            using (var connection = new SqliteConnection($"Data Source={database.DatabasePath}"))
            {
                connection.Open();
                using var command = connection.CreateCommand();
                command.CommandText = "UPDATE browser_schema_meta SET key = 'windows_local_app_library_v1' WHERE key = 'windows_local_app_library_v2'";
                command.ExecuteNonQuery();
            }

            var sync = database.ExportDirtySyncBatch("test-scope", "device-a", 500, limitPerCollection: 1);
            AssertTrue(sync.Contains(web, StringComparison.Ordinal));
            AssertFalse(sync.Contains(app, StringComparison.Ordinal));
            AssertFalse(sync.Contains(oldDownload, StringComparison.Ordinal));
            AssertEqual(0, database.LoadHistoryVisits(20).Count);
            AssertEqual(web, database.LoadBookmarkItems(20).Single().Address);
            var historyStore = new BrowserHistoryStore(database, filePath);
            AssertEqual(app, historyStore.LoadVisits().Single().Address);
            AssertEqual(1, historyStore.LoadVisits().Count);
            AssertEqual("Local Guest", bookmarkStore.Load().Items.Single(item => item.Address == app).Title);
            AssertTrue(bookmarkStore.RemoveAddress(oldDownload));
            AssertFalse(bookmarkStore.ContainsAddress(oldDownload));
            AssertTrue(bookmarkStore.AddOrUpdate("Updated Guest", app, DateTimeOffset.FromUnixTimeSeconds(999)));
            var restored = bookmarkStore.Load().Items.Single(item => item.Address == app);
            AssertEqual("Updated Guest", restored.Title);
            AssertEqual(100L, restored.CreatedAtUnixSeconds);
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
#endif
    ("ignores previously synced ACTR bookmarks when downloading after migration", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            const string old = "file:///C:/fixture/Old%20Guest.ACTR";
            const string web = "https://example.com/download.actr";
            var database = BrowserStorageDatabase.CreateForLegacyFile(filePath);
            var store = new BrowserBookmarkStore(database, filePath);
            AssertEqual(0, store.Load().Items.Count);

            var remoteBatch = ActriumCore.BuildBrowserStorageSyncBatchFromDirtyRowsJson("profile", "device-win", 200,
                $$"""
                [
                  {"record_type":"bookmark","id":"remote-web","origin_device_id":"remote",
                   "sync_revision":42,"sync_state":"remote","title":"Web","address":"{{web}}","created_at":100,"updated_at":200},
                  {"record_type":"bookmark","id":"remote-old-guest","origin_device_id":"remote",
                   "sync_revision":43,"sync_state":"remote","title":"Old Guest","address":"{{old}}","created_at":100,"updated_at":200}
                ]
                """);
            var response = ActriumCore.BuildBrowserStorageSyncCycleResponseJson(remoteBatch,
                """
                {"version":1,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-win",
                 "syncedAtUnixSeconds":201,"records":[],"cursors":[]}
                """);
            using var result = JsonDocument.Parse(database.ApplySyncCycleResponse(response));
            AssertTrue(result.RootElement.GetProperty("ackApplied").GetBoolean());
            AssertFalse(result.RootElement.GetProperty("cursorAckDeferred").GetBoolean());
            AssertEqual("43", QueryScalarString(database.DatabasePath,
                "SELECT cursor FROM browser_sync_cursors WHERE scope = 'profile' AND collection = 'bookmarks'"));
            var shared = database.LoadBookmarkItems(10);
            AssertEqual(1, shared.Count);
            AssertEqual(web, shared[0].Address);
            AssertFalse(store.ContainsAddress(old));
            AssertEqual(web, store.Load().Items.Single().Address);
            var remoteResult = result.RootElement.GetProperty("remoteApplyResult");
            AssertEqual(1, remoteResult.GetProperty("appliedCount").GetInt32());
            AssertEqual(0, remoteResult.GetProperty("conflicts").GetArrayLength());
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
    ("ignores previously synced ACTR history pages and visits when downloading after migration", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            const string old = "file:///C:/fixture/Old%20Guest.ACTR";
            const string web = "https://example.com/download.actr";
            var database = BrowserStorageDatabase.CreateForLegacyFile(filePath);
            var store = new BrowserHistoryStore(database, filePath);
            AssertEqual(0, store.LoadVisits().Count);

            var remoteBatch = ActriumCore.BuildBrowserStorageSyncBatchFromDirtyRowsJson("profile", "device-win", 200,
                $$"""
                [
                  {"record_type":"historyPage","origin_device_id":"remote","sync_revision":44,"sync_state":"remote",
                   "title":"Web","address":"{{web}}","visit_count":1,"created_at":100,"updated_at":200,"last_visited_at":200},
                  {"record_type":"historyPage","origin_device_id":"remote","sync_revision":45,"sync_state":"remote",
                   "title":"Old Guest","address":"{{old}}","visit_count":1,"created_at":100,"updated_at":200,"last_visited_at":200},
                  {"record_type":"historyVisit","id":"web-visit","origin_device_id":"remote","sync_revision":46,"sync_state":"remote",
                   "title":"Web","address":"{{web}}","visited_at":200},
                  {"record_type":"historyVisit","id":"old-guest-visit","origin_device_id":"remote","sync_revision":47,"sync_state":"remote",
                   "title":"Old Guest","address":"{{old}}","visited_at":200}
                ]
                """);
            var response = ActriumCore.BuildBrowserStorageSyncCycleResponseJson(remoteBatch,
                """
                {"version":1,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-win",
                 "syncedAtUnixSeconds":201,"records":[],"cursors":[]}
                """);
            using var result = JsonDocument.Parse(database.ApplySyncCycleResponse(response));
            AssertTrue(result.RootElement.GetProperty("ackApplied").GetBoolean());
            AssertFalse(result.RootElement.GetProperty("cursorAckDeferred").GetBoolean());
            AssertEqual("45", QueryScalarString(database.DatabasePath,
                "SELECT cursor FROM browser_sync_cursors WHERE scope = 'profile' AND collection = 'historyPages'"));
            AssertEqual("47", QueryScalarString(database.DatabasePath,
                "SELECT cursor FROM browser_sync_cursors WHERE scope = 'profile' AND collection = 'historyVisits'"));
            AssertEqual("1", QueryScalarString(database.DatabasePath, "SELECT COUNT(*) FROM browser_history_pages"));
            AssertEqual("1", QueryScalarString(database.DatabasePath, "SELECT COUNT(*) FROM browser_history_visits"));
            AssertEqual(web, store.LoadVisits().Single().Address);
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
#if ACTRIUM_CORE_BINDINGS
    ("keeps repeat ACTR visits local and removes old internal-page history", () =>
    {
        var filePath = CreateTempPath();
        try
        {
            const string actr = "actr://realm.example/k7m2q9xh/section%2F1";
            const string escapedActr = "actr://realm.example/k7m2q9xh/section%2f1";
            const string fake = "https://actro//about:history";
            const string web = "https://actro.example//about:history";
            var database = BrowserStorageDatabase.CreateForLegacyFile(filePath);
            var badItem = new BrowserHistoryItemSnapshot("History", fake, 300, 2);
            database.UpsertHistoryItem(badItem);
            database.InsertHistoryVisit(badItem);
            database.InsertHistoryVisit(badItem);

            var store = new BrowserHistoryStore(database, filePath);
            store.AddVisit("ACTR first", escapedActr + "?args=test-proof", DateTimeOffset.FromUnixTimeSeconds(100));
            store.AddVisit("ACTR second", actr, DateTimeOffset.FromUnixTimeSeconds(200));
            store.AddVisit("Website", web, DateTimeOffset.FromUnixTimeSeconds(250));
            foreach (var address in new[] { "about:history", "about:bookmarks", "about:settings", "actro://about:history", fake })
                store.AddVisit("Internal", address, DateTimeOffset.FromUnixTimeSeconds(400));

            var visits = store.LoadVisits();
            AssertEqual(3, visits.Count);
            AssertEqual(web, visits[0].Address);
            AssertEqual(actr, visits[1].Address);
            AssertEqual(actr, visits[2].Address);
            AssertEqual(2, store.Load().Items.Single(item => item.Address == actr).VisitCount);
            AssertEqual(web, database.LoadHistoryVisits(20).Single().Address);
            var snapshot = BrowserLibrarySnapshot.History(visits, 0);
            AssertEqual(actr, snapshot.Items[1].AppUrl);
            AssertFalse(JsonSerializer.Serialize(snapshot).Contains("test-proof", StringComparison.Ordinal));
            const string localApp = "file:///C:/fixture/Front.actr";
            AssertTrue(store.AddVisit("Local ACTR", localApp, DateTimeOffset.FromUnixTimeSeconds(50)));
            var sync = database.ExportDirtySyncBatch("test-scope", "device-a", 500, limitPerCollection: 1);
            AssertTrue(sync.Contains(web, StringComparison.Ordinal));
            AssertFalse(sync.Contains(actr, StringComparison.Ordinal));
            AssertFalse(sync.Contains(fake, StringComparison.Ordinal));
            AssertFalse(sync.Contains(localApp, StringComparison.Ordinal));

            AssertTrue(store.RemoveVisit(actr, visits[1].Id!));
            AssertEqual("ACTR first", store.Load().Items.Single(item => item.Address == actr).Title);
            AssertTrue(store.RemoveAddress(escapedActr));
            AssertTrue(store.RemoveAddress(localApp));
            AssertEqual(web, store.LoadVisits().Single().Address);
            store.Clear();
            AssertEqual(0, store.LoadVisits().Count);
        }
        finally
        {
            DeleteBrowserStoreFiles(filePath);
        }
        return Task.CompletedTask;
    }),
#endif
    ("ignores corrupt browser history files", () =>
    {
        var filePath = CreateTempPath();
        File.WriteAllText(filePath, "{not-json");
        var store = new BrowserHistoryStore(filePath);

        AssertEqual(0, store.Load().Items.Count);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("migrates legacy browser history json to sqlite", () =>
    {
        var filePath = CreateTempPath();
        var legacySnapshot = new BrowserHistorySnapshot(
            1,
            [new BrowserHistoryItemSnapshot("Docs", "https://example.com/docs", 100, 3)]);
        File.WriteAllText(filePath, JsonSerializer.Serialize(legacySnapshot));
        var store = new BrowserHistoryStore(filePath);

        var restored = store.Load();

        AssertEqual(1, restored.Items.Count);
        AssertEqual("https://example.com/docs", restored.Items[0].Address);
        AssertEqual(3, restored.Items[0].VisitCount);
        AssertTrue(File.Exists(BrowserStorageDatabase.GetDatabasePathForLegacyFile(filePath)));
        store.Clear();
        AssertEqual(0, store.Load().Items.Count);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("normalizes browser history snapshots", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserHistoryStore(filePath);
        var snapshot = store.CreateSnapshot(
            [
                new BrowserHistoryItemSnapshot("Future", "https://future.example", long.MaxValue, 0),
                new BrowserHistoryItemSnapshot("Past", "https://past.example", long.MinValue, -1),
            ]);

        AssertEqual(2, snapshot.Items.Count);
        AssertEqual(253402300799, snapshot.Items[0].VisitedAtUnixSeconds);
        AssertEqual(1, snapshot.Items[0].VisitCount);
        AssertEqual(0, snapshot.Items[1].VisitedAtUnixSeconds);
        AssertEqual(1, snapshot.Items[1].VisitCount);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("clears browser history", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserHistoryStore(filePath);

        store.AddVisit("Example", "https://example.com", DateTimeOffset.FromUnixTimeSeconds(100));
        AssertEqual(1, store.Load().Items.Count);
        store.Clear();
        AssertEqual(0, store.Load().Items.Count);
        DeleteBrowserStoreFiles(filePath);
        return Task.CompletedTask;
    }),
    ("keeps repeated start page reads free of database writes", () =>
    {
        var path = CreateTempDatabasePath();
        try
        {
            var bookmarks = new BrowserBookmarkStore(new BrowserStorageDatabase(path), path + ".bookmarks.json");
            var history = new BrowserHistoryStore(new BrowserStorageDatabase(path), path + ".history.json");
            AssertTrue(bookmarks.AddOrUpdate("Example", "https://example.com/", DateTimeOffset.UtcNow));
            AssertTrue(history.AddVisit("Recent", "https://recent.example.com/", DateTimeOffset.UtcNow));
            // Finish the one-time legacy import checks before observing repeated reads.
            bookmarks.Load();
            history.Load();
            using var observer = OpenSqlite(path);
            using var version = observer.CreateCommand();
            version.CommandText = "PRAGMA data_version";
            var before = version.ExecuteScalar();
            for (var i = 0; i < 2; i++)
            {
                var page = BrowserStartPagePolicy.Create(bookmarks.Load().Items, history.Load().Items);
                AssertEqual("https://example.com/", page.Favorites.Single().Address);
                AssertEqual("https://recent.example.com/", page.Recent.Single().Address);
            }
            AssertEqual(before, version.ExecuteScalar());
        }
        finally
        {
            DeleteDatabaseFiles(path);
        }
        return Task.CompletedTask;
    }),
    ("enforces history foreign keys on a fresh connection with a warm schema cache", () =>
    {
        var path = CreateTempDatabasePath();
        try
        {
            var database = new BrowserStorageDatabase(path);
            database.LoadHistoryItems(10);
            // A reused connection could still have foreign keys enabled by the initial schema SQL.
            SqliteConnection.ClearAllPools();
            try
            {
                database.InsertHistoryVisit(new BrowserHistoryItemSnapshot("Orphan", "https://example.com/", 100, 1));
                throw new InvalidOperationException("Accepted a visit without a history page.");
            }
            catch (SqliteException error) when (error.SqliteExtendedErrorCode == 787) // SQLITE_CONSTRAINT_FOREIGNKEY
            {
                AssertEqual("0", QueryScalarString(path, "SELECT COUNT(*) FROM browser_history_visits"));
            }
        }
        finally
        {
            DeleteDatabaseFiles(path);
        }
        return Task.CompletedTask;
    }),
    ("migrates a replacement database even when its SQLite schema counter matches", () =>
    {
        foreach (var missingMetadata in new[] { false, true })
        {
            var path = CreateTempDatabasePath();
            try
            {
                var database = new BrowserStorageDatabase(path);
                database.LoadHistoryItems(10);
                var counter = QueryScalarString(path, "PRAGMA schema_version");
                DeleteDatabaseFiles(path);
                CreateLegacyBrowserStorageDatabase(path, 1);
                // Simulate two independent files with the same number of schema changes.
                using (var replacement = OpenSqlite(path))
                {
                    if (missingMetadata)
                        ExecuteSql(replacement, "DROP TABLE browser_schema_meta");
                    ExecuteSql(replacement, $"PRAGMA schema_version = {counter}");
                }
                AssertEqual(counter, QueryScalarString(path, "PRAGMA schema_version"));
                AssertEqual("https://example.com/history-v1", database.LoadHistoryItems(10).Single().Address);
                AssertEqual(BrowserStorageDatabase.SchemaVersion.ToString(), QueryScalarString(path,
                    "SELECT value FROM browser_schema_meta WHERE key = 'browser_storage_schema_version'"));
            }
            finally
            {
                DeleteDatabaseFiles(path);
            }
        }
        return Task.CompletedTask;
    }),
    ("migrates browser storage sqlite v1 v2 v3 to v6", () =>
    {
        for (var legacyVersion = 1; legacyVersion <= 3; legacyVersion++)
        {
            var databasePath = CreateTempDatabasePath();
            try
            {
                CreateLegacyBrowserStorageDatabase(databasePath, legacyVersion);
                var database = new BrowserStorageDatabase(databasePath);

                var history = database.LoadHistoryItems(10);
                AssertEqual(1, history.Count);
                AssertEqual($"https://example.com/history-v{legacyVersion}", history[0].Address);
                AssertEqual(2, history[0].VisitCount);

                var bookmarks = database.LoadBookmarkItems(10);
                AssertEqual(1, bookmarks.Count);
                AssertEqual($"https://example.com/bookmark-v{legacyVersion}", bookmarks[0].Address);

                var session = database.LoadSessionSnapshot(BrowserStorageDatabase.DefaultSessionId);
                AssertEqual(1, session?.Tabs.Count);
                AssertEqual($"https://example.com/session-v{legacyVersion}", session?.Tabs[0].Address);

                AssertBrowserStorageV6Shape(databasePath, legacyVersion);
                using (var batch = JsonDocument.Parse(database.ExportDirtySyncBatch("profile", "device-win", 1234, 20)))
                {
                    AssertEqual("profile", batch.RootElement.GetProperty("scope").GetString());
                    AssertEqual("device-win", batch.RootElement.GetProperty("deviceId").GetString());
                    AssertTrue(BrowserSyncBatchHasRecord(batch, "historyPage", $"https://example.com/history-v{legacyVersion}"));
                    AssertTrue(BrowserSyncBatchHasRecord(batch, "historyVisit", $"visit-v{legacyVersion}"));
                    AssertTrue(BrowserSyncBatchHasRecord(batch, "bookmark", $"bookmark-v{legacyVersion}"));
                    AssertTrue(BrowserSyncBatchHasBookmarkOwner(batch, $"bookmark-v{legacyVersion}", "user", string.Empty));
                    AssertTrue(BrowserSyncBatchHasRecord(batch, "session", BrowserStorageDatabase.DefaultSessionId));
                    AssertTrue(BrowserSyncBatchHasRecord(batch, "sessionTab"));
                }

                using (var pushRequest = JsonDocument.Parse(database.ExportDirtySyncPushRequest("profile", "device-win", 1235, 20)))
                {
                    AssertEqual("push", pushRequest.RootElement.GetProperty("requestType").GetString());
                    AssertTrue(pushRequest.RootElement.TryGetProperty("pushBatch", out _));
                }

                AssertTrue(database.ApplySyncAckBatch($$"""
                    {
                        "version": 1,
                        "storageSchemaVersion": 6,
                        "scope": "profile",
                        "deviceId": "device-win",
                        "syncedAtUnixSeconds": 1240,
                        "records": [
                            {
                                "recordType": "historyPage",
                                "recordId": "https://example.com/history-v{{legacyVersion}}",
                                "syncRevision": 999
                            }
                        ],
                        "cursors": []
                    }
                    """));
                AssertEqual(
                    "synced",
                    QueryScalarString(
                        databasePath,
                        $"SELECT sync_state FROM browser_history_pages WHERE address = 'https://example.com/history-v{legacyVersion}'"));
                AssertEqual(
                    "999",
                    QueryScalarString(
                        databasePath,
                        $"SELECT sync_revision FROM browser_history_pages WHERE address = 'https://example.com/history-v{legacyVersion}'"));

                var remoteBatchJson = ActriumCore.BuildBrowserStorageSyncBatchFromDirtyRowsJson(
                    "profile",
                    "device-win",
                    1250,
                    $$"""
                    [
                        {
                            "record_type": "historyPage",
                            "record_id": "https://example.com/remote-v{{legacyVersion}}",
                            "sync_revision": {{1200 + legacyVersion}},
                            "sync_state": "remote",
                            "origin_device_id": "device-remote",
                            "updated_at": 1250,
                            "address": "https://example.com/remote-v{{legacyVersion}}",
                            "title": "Remote {{legacyVersion}}",
                            "visit_count": 3,
                            "last_visited_at": 1250,
                            "created_at": 1240
                        }
                    ]
                    """);
                var cycleResponseJson = ActriumCore.BuildBrowserStorageSyncCycleResponseJson(
                    remoteBatchJson,
                    """
                    {
                        "version": 1,
                        "storageSchemaVersion": 6,
                        "scope": "profile",
                        "deviceId": "device-win",
                        "syncedAtUnixSeconds": 1251,
                        "records": [],
                        "cursors": []
                    }
                    """);
                using (var cycleResult = JsonDocument.Parse(database.ApplySyncCycleResponse(cycleResponseJson)))
                {
                    AssertEqual("applyRemoteThenAck", cycleResult.RootElement.GetProperty("action").GetString());
                    AssertTrue(cycleResult.RootElement.GetProperty("ackApplied").GetBoolean());
                    AssertFalse(cycleResult.RootElement.GetProperty("cursorAckDeferred").GetBoolean());
                }
                AssertEqual(
                    $"Remote {legacyVersion}",
                    QueryScalarString(
                        databasePath,
                        $"SELECT title FROM browser_history_pages WHERE address = 'https://example.com/remote-v{legacyVersion}'"));
                AssertEqual(
                    $"{1200 + legacyVersion}",
                    QueryScalarString(
                        databasePath,
                        "SELECT cursor FROM browser_sync_cursors WHERE scope = 'profile' AND collection = 'historyPages'"));

                using (var requestPlan = JsonDocument.Parse(database.ExportSyncCycleRequestPlan(
                    "http://127.0.0.1:8787/",
                    "token-win-123",
                    "profile",
                    "device-win",
                    1260,
                    20)))
                {
                    var root = requestPlan.RootElement;
                    AssertEqual("POST", root.GetProperty("method").GetString());
                    AssertEqual("/v1/browser-storage/sync/cycle", root.GetProperty("path").GetString());
                    AssertEqual(
                        "http://127.0.0.1:8787/v1/browser-storage/sync/cycle",
                        root.GetProperty("url").GetString());
                    AssertTrue(root.GetProperty("headers").EnumerateArray().Any(header =>
                        string.Equals(header.GetProperty("name").GetString(), "Authorization", StringComparison.Ordinal)
                        && string.Equals(header.GetProperty("value").GetString(), "Bearer token-win-123", StringComparison.Ordinal)));

                    using var requestBody = JsonDocument.Parse(root.GetProperty("bodyJson").GetString() ?? "{}");
                    AssertEqual("push", requestBody.RootElement.GetProperty("pushRequest").GetProperty("requestType").GetString());
                    AssertTrue(requestBody.RootElement.GetProperty("cursors").EnumerateArray().Any(cursor =>
                        string.Equals(cursor.GetProperty("collection").GetString(), "historyPages", StringComparison.Ordinal)
                        && string.Equals(cursor.GetProperty("cursor").GetString(), $"{1200 + legacyVersion}", StringComparison.Ordinal)));
                }

                AssertTrue(database.DeleteBookmarkByAddress($"https://example.com/bookmark-v{legacyVersion}"));
                AssertEqual(
                    "1",
                    QueryScalarString(
                        databasePath,
                        $"SELECT is_deleted FROM browser_bookmarks WHERE id = 'bookmark-v{legacyVersion}'"));
                AssertFalse(string.IsNullOrWhiteSpace(QueryScalarString(
                    databasePath,
                    $"SELECT deleted_at FROM browser_bookmarks WHERE id = 'bookmark-v{legacyVersion}'")));

                using var tombstoneBatch = JsonDocument.Parse(database.ExportDirtySyncBatch("profile", "device-win", 1236, 20));
                AssertTrue(BrowserSyncBatchHasDeletedBookmark(tombstoneBatch, $"bookmark-v{legacyVersion}"));
            }
            finally
            {
                DeleteDatabaseFiles(databasePath);
            }
        }

        return Task.CompletedTask;
    }),
    ("runs browser storage sync client cycle", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        try
        {
            var database = new BrowserStorageDatabase(databasePath);
            database.UpsertHistoryItem(new BrowserHistoryItemSnapshot(
                "Local",
                "https://example.com/local",
                1300,
                1));
            database.InsertHistoryVisit(new BrowserHistoryItemSnapshot(
                "Local",
                "https://example.com/local",
                1300,
                1));

            var remoteBatchJson = ActriumCore.BuildBrowserStorageSyncBatchFromDirtyRowsJson(
                "profile",
                "device-win",
                1310,
                """
                [
                    {
                        "record_type": "historyPage",
                        "record_id": "https://example.com/sync-client-remote",
                        "sync_revision": 2001,
                        "sync_state": "remote",
                        "origin_device_id": "device-remote",
                        "updated_at": 1310,
                        "address": "https://example.com/sync-client-remote",
                        "title": "Remote From Client",
                        "visit_count": 2,
                        "last_visited_at": 1310,
                        "created_at": 1309
                    }
                ]
                """);
            var cycleResponseJson = ActriumCore.BuildBrowserStorageSyncCycleResponseJson(
                remoteBatchJson,
                """
                {
                    "version": 1,
                    "storageSchemaVersion": 6,
                    "scope": "profile",
                    "deviceId": "device-win",
                    "syncedAtUnixSeconds": 1311,
                    "records": [],
                    "cursors": []
                }
                """);
            var transport = new FakeBrowserStorageSyncTransport(cycleResponseJson);
            var client = new BrowserStorageSyncClient(database, transport);

            using var result = JsonDocument.Parse(await client.RunSyncCycleAsync(
                "http://127.0.0.1:8787/",
                "token-win-client",
                "profile",
                "device-win",
                1312,
                20));

            AssertTrue(result.RootElement.GetProperty("applied").GetBoolean());
            AssertEqual("success", result.RootElement.GetProperty("classification").GetString());
            AssertEqual("POST", transport.LastRequest?.Method);
            AssertEqual(
                "http://127.0.0.1:8787/v1/browser-storage/sync/cycle",
                transport.LastRequest?.Url.ToString());
            AssertEqual("Bearer token-win-client", transport.LastRequest?.Headers["Authorization"]);

            using var requestBody = JsonDocument.Parse(transport.LastRequest?.BodyJson ?? "{}");
            AssertEqual("push", requestBody.RootElement.GetProperty("pushRequest").GetProperty("requestType").GetString());
            AssertEqual(
                "Remote From Client",
                QueryScalarString(
                    databasePath,
                    "SELECT title FROM browser_history_pages WHERE address = 'https://example.com/sync-client-remote'"));
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
        }
    }),
    ("plans browser sync cloud provider adapter object space through Rust", () =>
    {
        using (var contract = JsonDocument.Parse(ActriumCore.LoadBrowserStorageSyncCloudProviderAdapterContractJson()))
        {
            AssertEqual(
                "cloudProviderAdapterPlan",
                contract.RootElement.GetProperty("planType").GetString());
            AssertEqual(
                "Actro/BrowserSync",
                contract.RootElement.GetProperty("objectSpace").GetProperty("rootPath").GetString());
            AssertTrue(contract.RootElement.GetProperty("operationBoundary").GetString()!.Contains(
                "coarse rounds",
                StringComparison.Ordinal));
        }

        var localFolderCapabilities = ActriumCore.LoadBrowserStorageSyncCloudLocalFolderCapabilitiesJson();
        using (var ready = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderAdapterPlanJson(
            localFolderCapabilities,
            1400)))
        {
            AssertEqual("cloudProviderAdapterPlan", ready.RootElement.GetProperty("planType").GetString());
            AssertEqual("ready", ready.RootElement.GetProperty("classification").GetString());
            AssertEqual("localFolder", ready.RootElement.GetProperty("adapterFamily").GetString());
            AssertTrue(ready.RootElement.GetProperty("productionReady").GetBoolean());
            AssertTrue(ready.RootElement.GetProperty("shouldAllowSync").GetBoolean());
            AssertFalse(ready.RootElement.GetProperty("shouldBlockSync").GetBoolean());
            AssertEqual(
                "Actro/BrowserSync/manifest.json",
                ready.RootElement.GetProperty("objectLayout").GetProperty("manifestPath").GetString());
        }

        using (var setup = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderAdapterPlanJson(
            """
            {
                "providerKind": "localFolder",
                "rootPath": "Wrong/BrowserSync",
                "revisionKind": "contentHash",
                "supportsPrefixList": true,
                "supportsPagedList": true,
                "supportsConditionalWrite": true,
                "supportsConditionalDelete": true,
                "supportsReadIfChanged": true,
                "supportsAtomicRename": false,
                "supportsAppFolder": true,
                "backgroundSync": "platformScheduled",
                "conflictResolution": "optimisticRevision",
                "maxObjectBytes": 8388608,
                "maxPageSize": 1000
            }
            """,
            1401)))
        {
            AssertEqual("providerSetupRequired", setup.RootElement.GetProperty("classification").GetString());
            AssertTrue(setup.RootElement.GetProperty("shouldBlockSync").GetBoolean());
            AssertEqual("configureActroBrowserSyncRoot", setup.RootElement.GetProperty("rootPathAction").GetString());
        }

        return Task.CompletedTask;
    }),
    ("classifies browser sync cloud provider connection state through Rust", () =>
    {
        using (var contract = JsonDocument.Parse(ActriumCore.LoadBrowserStorageSyncCloudProviderConnectionContractJson()))
        {
            AssertEqual(
                "cloudProviderConnectionStatusPolicy",
                contract.RootElement.GetProperty("planType").GetString());
            AssertTrue(contract.RootElement.GetProperty("productConstraint").GetString()!.Contains(
                "No Actrium product server",
                StringComparison.Ordinal));
        }

        using (var ready = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderConnectionStatusPolicyJson(
            """
            {
                "providerKind": "localFolder",
                "scope": "profile",
                "deviceId": "device-win",
                "connectionState": "connected",
                "credentialState": "available",
                "membershipStatus": "active",
                "cloudStoreReady": true
            }
            """,
            0,
            1700)))
        {
            AssertEqual("ready", ready.RootElement.GetProperty("classification").GetString());
            AssertTrue(ready.RootElement.GetProperty("shouldAttemptSync").GetBoolean());
            AssertFalse(ready.RootElement.GetProperty("shouldAttemptMembership").GetBoolean());
            AssertEqual("idle", ready.RootElement.GetProperty("schedulerAction").GetString());
        }

        using (var missingMembership = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderConnectionStatusPolicyJson(
            """
            {
                "providerKind": "googleDrive",
                "providerAccountId": "user@example.com",
                "scope": "profile",
                "deviceId": "device-win",
                "connectionState": "connected",
                "credentialState": "available",
                "membershipStatus": "missing",
                "cloudStoreReady": true
            }
            """,
            0,
            1701)))
        {
            AssertEqual("membershipRequired", missingMembership.RootElement.GetProperty("classification").GetString());
            AssertTrue(missingMembership.RootElement.GetProperty("shouldAttemptMembership").GetBoolean());
            AssertFalse(missingMembership.RootElement.GetProperty("shouldAttemptSync").GetBoolean());
            AssertEqual("runCloudMembership", missingMembership.RootElement.GetProperty("schedulerAction").GetString());
            AssertEqual("writeCloudMembership", missingMembership.RootElement.GetProperty("providerAction").GetString());
        }

        using (var retry = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderConnectionStatusPolicyJson(
            """
            {
                "providerKind": "oneDrive",
                "providerAccountId": "onedrive-user",
                "connectionState": "connecting",
                "credentialState": "available",
                "membershipStatus": "active",
                "cloudStoreReady": true,
                "lastProviderErrorKind": "network"
            }
            """,
            1,
            1702)))
        {
            AssertEqual("providerUnavailable", retry.RootElement.GetProperty("classification").GetString());
            AssertTrue(retry.RootElement.GetProperty("shouldRetry").GetBoolean());
            AssertEqual(10, retry.RootElement.GetProperty("retryDelaySeconds").GetInt32());
            AssertEqual("scheduleRetry", retry.RootElement.GetProperty("schedulerAction").GetString());
        }

        return Task.CompletedTask;
    }),
    ("classifies browser sync cloud provider errors through Rust", () =>
    {
        using (var policy = JsonDocument.Parse(ActriumCore.LoadBrowserStorageSyncCloudProviderErrorPolicyJson()))
        {
            AssertEqual(
                "cloudProviderErrorClassification",
                policy.RootElement.GetProperty("planType").GetString());
            AssertTrue(policy.RootElement.GetProperty("policyBoundary").GetString()!.Contains(
                "coarse native/provider rounds",
                StringComparison.Ordinal));
        }

        using (var reread = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderErrorClassificationJson(
            """
            {
                "providerKind": "googleDrive",
                "errors": [
                    {
                        "operationIndex": 1,
                        "operationType": "writeManifest",
                        "path": "Actro/BrowserSync/manifest.json",
                        "providerStatusCode": 412,
                        "message": "etag mismatch"
                    }
                ]
            }
            """,
            0,
            1703)))
        {
            AssertEqual("cloudStateRereadRequired", reread.RootElement.GetProperty("classification").GetString());
            AssertTrue(reread.RootElement.GetProperty("shouldRereadCloud").GetBoolean());
            AssertEqual("runCloudReread", reread.RootElement.GetProperty("schedulerAction").GetString());
            AssertEqual(
                "conflict",
                reread.RootElement.GetProperty("errors")[0].GetProperty("canonicalErrorKind").GetString());

            using var diagnostics = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderDiagnosticsJson(
                string.Empty,
                string.Empty,
                reread.RootElement.GetRawText(),
                string.Empty,
                string.Empty,
                1705));
            AssertEqual("cloudConflict", diagnostics.RootElement.GetProperty("classification").GetString());
            AssertEqual(
                "cloudStateRereadRequired",
                diagnostics.RootElement.GetProperty("providerErrorClassification").GetString());
            AssertTrue(diagnostics.RootElement.GetProperty("pendingCloudReread").GetBoolean());
        }

        using (var retry = JsonDocument.Parse(ActriumCore.BuildBrowserStorageSyncCloudProviderErrorClassificationJson(
            """
            {
                "providerKind": "oneDrive",
                "operationResults": [
                    {
                        "operationIndex": 2,
                        "operationType": "listLogs",
                        "success": false,
                        "providerStatusCode": 503
                    }
                ]
            }
            """,
            1,
            1704)))
        {
            AssertEqual("providerUnavailable", retry.RootElement.GetProperty("classification").GetString());
            AssertTrue(retry.RootElement.GetProperty("shouldRetry").GetBoolean());
            AssertEqual(10, retry.RootElement.GetProperty("retryDelaySeconds").GetInt32());
            AssertEqual("retryProviderOperation", retry.RootElement.GetProperty("providerAction").GetString());
        }

        return Task.CompletedTask;
    }),
    ("runs browser storage local-folder cloud sync client cycle", async () =>
    {
        var remoteDatabasePath = CreateTempDatabasePath();
        var localDatabasePath = CreateTempDatabasePath();
        var cloudRoot = CreateTempDirectoryPath();
        try
        {
            var remoteDatabase = new BrowserStorageDatabase(remoteDatabasePath);
            remoteDatabase.UpsertHistoryItem(new BrowserHistoryItemSnapshot(
                "Remote Local Folder",
                "https://example.com/local-folder-remote",
                1700,
                1));
            remoteDatabase.InsertHistoryVisit(new BrowserHistoryItemSnapshot(
                "Remote Local Folder",
                "https://example.com/local-folder-remote",
                1700,
                1));

            var remoteClient = new BrowserStorageSyncClient(remoteDatabase);
            using (var seedResult = JsonDocument.Parse(await remoteClient.RunLocalFolderSyncCycleAsync(
                cloudRoot,
                "profile",
                "device-remote",
                1710,
                20,
                observedAtUnixSeconds: 1710)))
            {
                AssertEqual("cloudLocalFolderCycle", seedResult.RootElement.GetProperty("endpointType").GetString());
                AssertEqual("localFolder", seedResult.RootElement.GetProperty("providerKind").GetString());
                AssertEqual(
                    "cloudStoreCapabilityPreflight",
                    seedResult.RootElement.GetProperty("capabilityPreflight").GetProperty("planType").GetString());
                AssertEqual(
                    "ready",
                    seedResult.RootElement.GetProperty("capabilityPreflight").GetProperty("classification").GetString());
                AssertEqual(
                    "localfolder",
                    seedResult.RootElement.GetProperty("capabilityPreflight").GetProperty("capabilities").GetProperty("providerKind").GetString());
                AssertEqual(
                    "contenthash",
                    seedResult.RootElement.GetProperty("capabilityPreflight").GetProperty("capabilities").GetProperty("revisionKind").GetString());
                AssertTrue(seedResult.RootElement.GetProperty("capabilityPreflight").GetProperty("shouldAllowSync").GetBoolean());
                AssertEqual(
                    "cloudCompatibilityPreflight",
                    seedResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("planType").GetString());
                AssertEqual(
                    "compatible",
                    seedResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("classification").GetString());
                AssertEqual(0, seedResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("documentCount").GetInt32());
                AssertEqual(JsonValueKind.Null, seedResult.RootElement.GetProperty("schemaRolloutPlan").ValueKind);
                AssertEqual(JsonValueKind.Null, seedResult.RootElement.GetProperty("schemaMigrationPlaybook").ValueKind);
                AssertEqual(JsonValueKind.Null, seedResult.RootElement.GetProperty("recoverySnapshotRound").ValueKind);
                AssertEqual("success", seedResult.RootElement.GetProperty("classification").GetString());
                AssertTrue(seedResult.RootElement.GetProperty("applyResult").GetProperty("ackApplied").GetBoolean());
                AssertEqual(
                    "compactionRound",
                    seedResult.RootElement.GetProperty("compactionRound").GetProperty("planType").GetString());
                AssertTrue(seedResult.RootElement.GetProperty("compactionRound").GetProperty("completed").GetBoolean());
                AssertEqual(
                    "nothingToCompact",
                    seedResult.RootElement.GetProperty("compactionRound").GetProperty("clientAction").GetString());
                AssertEqual(
                    "cleanupRound",
                    seedResult.RootElement.GetProperty("cleanupRound").GetProperty("planType").GetString());
                AssertTrue(seedResult.RootElement.GetProperty("cleanupRound").GetProperty("cleanupCompleted").GetBoolean());
                AssertEqual(
                    "nothingToCleanup",
                    seedResult.RootElement.GetProperty("cleanupRound").GetProperty("clientAction").GetString());
                AssertEqual(
                    "applyLocalAck",
                    seedResult.RootElement.GetProperty("attemptPlan").GetProperty("attemptAction").GetString());
                AssertEqual(
                    "cloudCycleScheduleState",
                    seedResult.RootElement.GetProperty("scheduleState").GetProperty("planType").GetString());
                AssertEqual(
                    "cloudCycleLoopPlan",
                    seedResult.RootElement.GetProperty("loopPlan").GetProperty("planType").GetString());
                AssertEqual(1, seedResult.RootElement.GetProperty("loopPlan").GetProperty("roundCount").GetInt32());
                AssertEqual(
                    "applyLocalAck",
                    seedResult.RootElement.GetProperty("loopPlan").GetProperty("finalAction").GetString());
                AssertEqual(
                    "cloudProviderDiagnostics",
                    seedResult.RootElement.GetProperty("providerDiagnostics").GetProperty("planType").GetString());
                AssertEqual(
                    "success",
                    seedResult.RootElement.GetProperty("providerDiagnostics").GetProperty("cycleClassification").GetString());
                AssertEqual(
                    "compatible",
                    seedResult.RootElement.GetProperty("providerDiagnostics").GetProperty("compatibilityClassification").GetString());
                AssertEqual(
                    "cloudObservabilityEvent",
                    seedResult.RootElement.GetProperty("observabilityEvent").GetProperty("planType").GetString());
                AssertEqual(
                    "success",
                    seedResult.RootElement.GetProperty("observabilityEvent").GetProperty("classification").GetString());
                AssertTrue(seedResult.RootElement.GetProperty("observabilityEvent").GetProperty("redactedExportAllowed").GetBoolean());
            }

            AssertTrue(File.Exists(Path.Combine(cloudRoot, "Actro", "BrowserSync", "manifest.json")));

            var localDatabase = new BrowserStorageDatabase(localDatabasePath);
            var localClient = new BrowserStorageSyncClient(localDatabase);
            using var pullResult = JsonDocument.Parse(await localClient.RunLocalFolderSyncCycleAsync(
                cloudRoot,
                "profile",
                "device-win",
                1720,
                20,
                observedAtUnixSeconds: 1720));

            AssertEqual("cloudLocalFolderCycle", pullResult.RootElement.GetProperty("endpointType").GetString());
            AssertEqual(
                "ready",
                pullResult.RootElement.GetProperty("capabilityPreflight").GetProperty("classification").GetString());
            AssertEqual(
                "cloudCompatibilityPreflight",
                pullResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("planType").GetString());
            AssertEqual(
                "compatible",
                pullResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("classification").GetString());
            AssertTrue(pullResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("documentCount").GetInt32() > 0);
            AssertEqual(JsonValueKind.Null, pullResult.RootElement.GetProperty("schemaRolloutPlan").ValueKind);
            AssertEqual(JsonValueKind.Null, pullResult.RootElement.GetProperty("schemaMigrationPlaybook").ValueKind);
            AssertEqual(JsonValueKind.Null, pullResult.RootElement.GetProperty("recoverySnapshotRound").ValueKind);
            AssertEqual("success", pullResult.RootElement.GetProperty("classification").GetString());
            AssertTrue(pullResult.RootElement.GetProperty("applied").GetBoolean());
            AssertTrue(pullResult.RootElement.GetProperty("applyResult").GetProperty("remoteApplied").GetBoolean());
            AssertEqual(
                "compactionRound",
                pullResult.RootElement.GetProperty("compactionRound").GetProperty("planType").GetString());
            AssertTrue(pullResult.RootElement.GetProperty("compactionRound").GetProperty("completed").GetBoolean());
            AssertEqual(
                "nothingToCompact",
                pullResult.RootElement.GetProperty("compactionRound").GetProperty("clientAction").GetString());
            AssertEqual(
                "cleanupRound",
                pullResult.RootElement.GetProperty("cleanupRound").GetProperty("planType").GetString());
            AssertTrue(pullResult.RootElement.GetProperty("cleanupRound").GetProperty("cleanupCompleted").GetBoolean());
            AssertEqual(
                "nothingToCleanup",
                pullResult.RootElement.GetProperty("cleanupRound").GetProperty("clientAction").GetString());
            AssertEqual(
                "applyRemoteBatch",
                pullResult.RootElement.GetProperty("attemptPlan").GetProperty("attemptAction").GetString());
            AssertEqual(
                "cloudCycleScheduleState",
                pullResult.RootElement.GetProperty("scheduleState").GetProperty("planType").GetString());
            AssertEqual(
                "cloudCycleLoopPlan",
                pullResult.RootElement.GetProperty("loopPlan").GetProperty("planType").GetString());
            AssertEqual(
                "applyRemoteBatch",
                pullResult.RootElement.GetProperty("loopPlan").GetProperty("finalAction").GetString());
            AssertEqual(
                "cloudProviderDiagnostics",
                pullResult.RootElement.GetProperty("providerDiagnostics").GetProperty("planType").GetString());
            AssertEqual(
                "success",
                pullResult.RootElement.GetProperty("providerDiagnostics").GetProperty("cycleClassification").GetString());
            AssertEqual(
                "compatible",
                pullResult.RootElement.GetProperty("providerDiagnostics").GetProperty("compatibilityClassification").GetString());
            AssertEqual(
                "cloudObservabilityEvent",
                pullResult.RootElement.GetProperty("observabilityEvent").GetProperty("planType").GetString());
            AssertEqual(
                "success",
                pullResult.RootElement.GetProperty("observabilityEvent").GetProperty("classification").GetString());
            AssertTrue(pullResult.RootElement.GetProperty("observabilityEvent").GetProperty("redactedExportAllowed").GetBoolean());
            AssertEqual(
                "Remote Local Folder",
                QueryScalarString(
                    localDatabasePath,
                    "SELECT title FROM browser_history_pages WHERE address = 'https://example.com/local-folder-remote'"));
            AssertEqual(
                "1",
                QueryScalarString(
                    localDatabasePath,
                    "SELECT COUNT(*) FROM browser_history_visits WHERE address = 'https://example.com/local-folder-remote'"));

            var manifestPath = Path.Combine(cloudRoot, "Actro", "BrowserSync", "manifest.json");
            var manifest = JsonNode.Parse(File.ReadAllText(manifestPath))!.AsObject();
            manifest["storageSchemaVersion"] = BrowserStorageDatabase.SchemaVersion + 1;
            File.WriteAllText(manifestPath, manifest.ToJsonString());

            using var blockedResult = JsonDocument.Parse(await localClient.RunLocalFolderSyncCycleAsync(
                cloudRoot,
                "profile",
                "device-win",
                1730,
                20,
                observedAtUnixSeconds: 1730));

            AssertEqual("clientUpgradeRequired", blockedResult.RootElement.GetProperty("classification").GetString());
            AssertFalse(blockedResult.RootElement.GetProperty("applied").GetBoolean());
            AssertEqual(JsonValueKind.Null, blockedResult.RootElement.GetProperty("cycleRound").ValueKind);
            AssertEqual(JsonValueKind.Null, blockedResult.RootElement.GetProperty("compactionRound").ValueKind);
            AssertEqual(JsonValueKind.Null, blockedResult.RootElement.GetProperty("cleanupRound").ValueKind);
            AssertEqual(
                "cloudCompatibilityPreflight",
                blockedResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("classification").GetString());
            AssertTrue(blockedResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("shouldBlockSync").GetBoolean());
            AssertEqual(
                "cloudSchemaRolloutPlan",
                blockedResult.RootElement.GetProperty("schemaRolloutPlan").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedResult.RootElement.GetProperty("schemaRolloutPlan").GetProperty("classification").GetString());
            AssertTrue(blockedResult.RootElement.GetProperty("schemaRolloutPlan").GetProperty("shouldBlockSync").GetBoolean());
            AssertEqual(
                "cloudSchemaMigrationPlaybook",
                blockedResult.RootElement.GetProperty("schemaMigrationPlaybook").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedResult.RootElement.GetProperty("schemaMigrationPlaybook").GetProperty("classification").GetString());
            AssertTrue(blockedResult.RootElement.GetProperty("schemaMigrationPlaybook").GetProperty("requiresClientUpgrade").GetBoolean());
            AssertFalse(blockedResult.RootElement.GetProperty("schemaMigrationPlaybook").GetProperty("requiresProviderBackup").GetBoolean());
            AssertEqual(
                "recoverySnapshotRound",
                blockedResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("planType").GetString());
            AssertTrue(blockedResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("completed").GetBoolean());
            AssertEqual(
                "upgradeClient",
                blockedResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("clientAction").GetString());
            AssertEqual(
                "cloudRecoverySnapshotResult",
                blockedResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("resultPlan").GetProperty("planType").GetString());
            AssertFalse(blockedResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("resultPlan").GetProperty("snapshotRequested").GetBoolean());
            AssertEqual(
                "clientUpgradeRequired",
                blockedResult.RootElement.GetProperty("providerDiagnostics").GetProperty("classification").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedResult.RootElement.GetProperty("providerDiagnostics").GetProperty("compatibilityClassification").GetString());
        }
        finally
        {
            DeleteDatabaseFiles(remoteDatabasePath);
            DeleteDatabaseFiles(localDatabasePath);
            if (Directory.Exists(cloudRoot))
            {
                Directory.Delete(cloudRoot, recursive: true);
            }
        }
    }),
    ("runs browser storage local-folder cloud membership client round", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        var cloudRoot = CreateTempDirectoryPath();
        try
        {
            var database = new BrowserStorageDatabase(databasePath);
            var client = new BrowserStorageSyncClient(database);
            var joinRequestJson = JsonSerializer.Serialize(new Dictionary<string, object>
            {
                ["scope"] = "profile",
                ["actorDeviceId"] = "device-win",
                ["memberDeviceId"] = "device-win",
                ["displayName"] = "Actrium Windows",
                ["platform"] = "Windows",
                ["membershipAction"] = "connect",
                ["generatedAtUnixSeconds"] = 1810,
            });

            using (var joinResult = JsonDocument.Parse(await client.RunLocalFolderMembershipRoundAsync(
                cloudRoot,
                joinRequestJson,
                1810)))
            {
                AssertEqual("cloudLocalFolderMembership", joinResult.RootElement.GetProperty("endpointType").GetString());
                AssertEqual("localFolder", joinResult.RootElement.GetProperty("providerKind").GetString());
                AssertEqual(
                    "ready",
                    joinResult.RootElement.GetProperty("capabilityPreflight").GetProperty("classification").GetString());
                AssertEqual(
                    "compatible",
                    joinResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("classification").GetString());
                AssertEqual(0, joinResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("documentCount").GetInt32());
                AssertEqual(JsonValueKind.Null, joinResult.RootElement.GetProperty("schemaRolloutPlan").ValueKind);
                AssertEqual(JsonValueKind.Null, joinResult.RootElement.GetProperty("schemaMigrationPlaybook").ValueKind);
                AssertEqual(JsonValueKind.Null, joinResult.RootElement.GetProperty("recoverySnapshotRound").ValueKind);
                AssertEqual(
                    "cloudMembershipStatusPolicy",
                    joinResult.RootElement.GetProperty("statusPolicy").GetProperty("planType").GetString());
                AssertEqual(
                    "success",
                    joinResult.RootElement.GetProperty("statusPolicy").GetProperty("classification").GetString());
                AssertEqual(
                    "finishCloudDeviceJoined",
                    joinResult.RootElement.GetProperty("statusPolicy").GetProperty("clientAction").GetString());
                AssertEqual(
                    "cloudMembershipScheduleState",
                    joinResult.RootElement.GetProperty("scheduleState").GetProperty("planType").GetString());
                AssertEqual(
                    "success",
                    joinResult.RootElement.GetProperty("scheduleState").GetProperty("classification").GetString());
                AssertEqual(
                    "idle",
                    joinResult.RootElement.GetProperty("scheduleState").GetProperty("schedulerAction").GetString());
                AssertEqual(0, joinResult.RootElement.GetProperty("scheduleState").GetProperty("nextRetryAttempt").GetInt32());
                AssertEqual(
                    "cloudMembershipAttemptPlan",
                    joinResult.RootElement.GetProperty("attemptPlan").GetProperty("planType").GetString());
                AssertEqual(
                    "success",
                    joinResult.RootElement.GetProperty("attemptPlan").GetProperty("classification").GetString());
                AssertEqual(
                    "finishCloudDeviceJoined",
                    joinResult.RootElement.GetProperty("attemptPlan").GetProperty("attemptAction").GetString());
                AssertTrue(joinResult.RootElement.GetProperty("attemptPlan").GetProperty("shouldFinishMembership").GetBoolean());
                AssertEqual(
                    "cloudMembershipLoopPlan",
                    joinResult.RootElement.GetProperty("loopPlan").GetProperty("planType").GetString());
                AssertEqual(1, joinResult.RootElement.GetProperty("loopPlan").GetProperty("roundCount").GetInt32());
                AssertEqual(
                    "finishCloudDeviceJoined",
                    joinResult.RootElement.GetProperty("loopPlan").GetProperty("finalAction").GetString());
                AssertEqual(1, joinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("attemptCount").GetInt32());
                AssertEqual(1, joinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("completedAttemptCount").GetInt32());
                AssertEqual(1, joinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("finishMembershipAttemptCount").GetInt32());
                AssertEqual(
                    "finishCloudDeviceJoined",
                    joinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("finalAction").GetString());
                AssertEqual(
                    "cloudProviderDiagnostics",
                    joinResult.RootElement.GetProperty("providerDiagnostics").GetProperty("planType").GetString());
                AssertEqual(
                    "compatible",
                    joinResult.RootElement.GetProperty("providerDiagnostics").GetProperty("compatibilityClassification").GetString());
                AssertEqual(
                    "success",
                    joinResult.RootElement.GetProperty("providerDiagnostics").GetProperty("scheduleClassification").GetString());
                AssertEqual(
                    "cloudObservabilityEvent",
                    joinResult.RootElement.GetProperty("observabilityEvent").GetProperty("planType").GetString());
                AssertEqual(
                    "finishCloudDeviceJoined",
                    joinResult.RootElement.GetProperty("observabilityEvent").GetProperty("finalAction").GetString());
                AssertEqual("success", joinResult.RootElement.GetProperty("classification").GetString());
                AssertTrue(joinResult.RootElement.GetProperty("completed").GetBoolean());
                AssertFalse(joinResult.RootElement.GetProperty("shouldRetry").GetBoolean());
                AssertFalse(joinResult.RootElement.GetProperty("shouldReread").GetBoolean());
                AssertEqual("finishCloudDeviceJoined", joinResult.RootElement.GetProperty("clientAction").GetString());
                AssertEqual(
                    "membershipRound",
                    joinResult.RootElement.GetProperty("membershipRound").GetProperty("planType").GetString());
                AssertEqual(
                    "join",
                    joinResult.RootElement.GetProperty("membershipRound").GetProperty("membershipAction").GetString());
            }

            AssertTrue(File.Exists(Path.Combine(cloudRoot, "Actro", "BrowserSync", "manifest.json")));
            AssertTrue(File.Exists(Path.Combine(cloudRoot, "Actro", "BrowserSync", "devices", "device-win.json")));

            var revokeRequestJson = JsonSerializer.Serialize(new Dictionary<string, object>
            {
                ["scope"] = "profile",
                ["actorDeviceId"] = "device-win",
                ["memberDeviceId"] = "device-win",
                ["membershipAction"] = "revoke",
                ["generatedAtUnixSeconds"] = 1830,
            });

            using var revokeResult = JsonDocument.Parse(await client.RunLocalFolderMembershipRoundAsync(
                cloudRoot,
                revokeRequestJson,
                1830));

            AssertEqual("cloudLocalFolderMembership", revokeResult.RootElement.GetProperty("endpointType").GetString());
            AssertEqual("success", revokeResult.RootElement.GetProperty("classification").GetString());
            AssertEqual(
                "compatible",
                revokeResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("classification").GetString());
            AssertTrue(revokeResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("documentCount").GetInt32() > 0);
            AssertEqual(
                "compatible",
                revokeResult.RootElement.GetProperty("providerDiagnostics").GetProperty("compatibilityClassification").GetString());
            AssertEqual(
                "cloudObservabilityEvent",
                revokeResult.RootElement.GetProperty("observabilityEvent").GetProperty("planType").GetString());
            AssertEqual(JsonValueKind.Null, revokeResult.RootElement.GetProperty("schemaRolloutPlan").ValueKind);
            AssertEqual(JsonValueKind.Null, revokeResult.RootElement.GetProperty("schemaMigrationPlaybook").ValueKind);
            AssertEqual(JsonValueKind.Null, revokeResult.RootElement.GetProperty("recoverySnapshotRound").ValueKind);
            AssertEqual(
                "cloudMembershipStatusPolicy",
                revokeResult.RootElement.GetProperty("statusPolicy").GetProperty("planType").GetString());
            AssertEqual(
                "success",
                revokeResult.RootElement.GetProperty("statusPolicy").GetProperty("classification").GetString());
            AssertEqual(
                "finishCloudDeviceRevoked",
                revokeResult.RootElement.GetProperty("statusPolicy").GetProperty("clientAction").GetString());
            AssertEqual(
                "cloudMembershipScheduleState",
                revokeResult.RootElement.GetProperty("scheduleState").GetProperty("planType").GetString());
            AssertEqual(
                "success",
                revokeResult.RootElement.GetProperty("scheduleState").GetProperty("classification").GetString());
            AssertEqual(
                "idle",
                revokeResult.RootElement.GetProperty("scheduleState").GetProperty("schedulerAction").GetString());
            AssertEqual(
                "cloudMembershipAttemptPlan",
                revokeResult.RootElement.GetProperty("attemptPlan").GetProperty("planType").GetString());
            AssertEqual(
                "success",
                revokeResult.RootElement.GetProperty("attemptPlan").GetProperty("classification").GetString());
            AssertEqual(
                "finishCloudDeviceRevoked",
                revokeResult.RootElement.GetProperty("attemptPlan").GetProperty("attemptAction").GetString());
            AssertEqual(
                "cloudMembershipLoopPlan",
                revokeResult.RootElement.GetProperty("loopPlan").GetProperty("planType").GetString());
            AssertEqual(1, revokeResult.RootElement.GetProperty("loopPlan").GetProperty("roundCount").GetInt32());
            AssertEqual(
                "finishCloudDeviceRevoked",
                revokeResult.RootElement.GetProperty("loopPlan").GetProperty("finalAction").GetString());
            AssertEqual(1, revokeResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("attemptCount").GetInt32());
            AssertEqual(1, revokeResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("finishMembershipAttemptCount").GetInt32());
            AssertEqual(
                "finishCloudDeviceRevoked",
                revokeResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("finalAction").GetString());
            AssertTrue(revokeResult.RootElement.GetProperty("completed").GetBoolean());
            AssertEqual("finishCloudDeviceRevoked", revokeResult.RootElement.GetProperty("clientAction").GetString());
            AssertEqual(
                "revoke",
                revokeResult.RootElement.GetProperty("membershipRound").GetProperty("membershipAction").GetString());
            AssertEqual(
                "revoked",
                revokeResult.RootElement.GetProperty("membershipRound").GetProperty("memberStatus").GetString());

            var manifestPath = Path.Combine(cloudRoot, "Actro", "BrowserSync", "manifest.json");
            using var manifest = JsonDocument.Parse(File.ReadAllText(manifestPath));
            AssertTrue(manifest.RootElement.GetProperty("devices").EnumerateArray().Any(device =>
                device.GetProperty("deviceId").GetString() == "device-win"
                && device.GetProperty("status").GetString() == "revoked"));
            var mutatedManifest = JsonNode.Parse(File.ReadAllText(manifestPath))!.AsObject();
            mutatedManifest["storageSchemaVersion"] = BrowserStorageDatabase.SchemaVersion + 1;
            File.WriteAllText(manifestPath, mutatedManifest.ToJsonString());

            var blockedJoinRequestJson = JsonSerializer.Serialize(new Dictionary<string, object>
            {
                ["scope"] = "profile",
                ["actorDeviceId"] = "device-win",
                ["memberDeviceId"] = "device-win-2",
                ["displayName"] = "Actrium Windows 2",
                ["platform"] = "Windows",
                ["membershipAction"] = "connect",
                ["generatedAtUnixSeconds"] = 1840,
            });

            using var blockedJoinResult = JsonDocument.Parse(await client.RunLocalFolderMembershipRoundAsync(
                cloudRoot,
                blockedJoinRequestJson,
                1840));

            AssertEqual("clientUpgradeRequired", blockedJoinResult.RootElement.GetProperty("classification").GetString());
            AssertFalse(blockedJoinResult.RootElement.GetProperty("completed").GetBoolean());
            AssertTrue(blockedJoinResult.RootElement.GetProperty("compatibilityPreflight").GetProperty("shouldBlockSync").GetBoolean());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("membershipRound").GetProperty("planningErrorKind").GetString());
            AssertEqual(
                "cloudMembershipStatusPolicy",
                blockedJoinResult.RootElement.GetProperty("statusPolicy").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("statusPolicy").GetProperty("classification").GetString());
            AssertEqual(
                "upgradeClient",
                blockedJoinResult.RootElement.GetProperty("statusPolicy").GetProperty("clientAction").GetString());
            AssertEqual(
                "cloudMembershipScheduleState",
                blockedJoinResult.RootElement.GetProperty("scheduleState").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("scheduleState").GetProperty("classification").GetString());
            AssertTrue(blockedJoinResult.RootElement.GetProperty("scheduleState").GetProperty("requiresUserAction").GetBoolean());
            AssertEqual(
                "upgradeClient",
                blockedJoinResult.RootElement.GetProperty("scheduleState").GetProperty("userAction").GetString());
            AssertEqual(
                "cloudMembershipAttemptPlan",
                blockedJoinResult.RootElement.GetProperty("attemptPlan").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("attemptPlan").GetProperty("classification").GetString());
            AssertEqual(
                "upgradeClient",
                blockedJoinResult.RootElement.GetProperty("attemptPlan").GetProperty("attemptAction").GetString());
            AssertTrue(blockedJoinResult.RootElement.GetProperty("attemptPlan").GetProperty("requiresUserAction").GetBoolean());
            AssertTrue(blockedJoinResult.RootElement.GetProperty("attemptPlan").GetProperty("shouldStopUntilRecovery").GetBoolean());
            AssertEqual(
                "cloudMembershipLoopPlan",
                blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("planType").GetString());
            AssertEqual(1, blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("roundCount").GetInt32());
            AssertEqual(
                "upgradeClient",
                blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("finalAction").GetString());
            AssertTrue(blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("shouldStopUntilRecovery").GetBoolean());
            AssertEqual(1, blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("attemptCount").GetInt32());
            AssertEqual(1, blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("stopUntilRecoveryAttemptCount").GetInt32());
            AssertEqual(
                "upgradeClient",
                blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("finalAction").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("loopPlan").GetProperty("loopSummary").GetProperty("finalClassification").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("providerDiagnostics").GetProperty("classification").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("providerDiagnostics").GetProperty("compatibilityClassification").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("providerDiagnostics").GetProperty("scheduleClassification").GetString());
            AssertEqual(
                "cloudObservabilityEvent",
                blockedJoinResult.RootElement.GetProperty("observabilityEvent").GetProperty("planType").GetString());
            AssertEqual(
                "cloudSchemaRolloutPlan",
                blockedJoinResult.RootElement.GetProperty("schemaRolloutPlan").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("schemaRolloutPlan").GetProperty("classification").GetString());
            AssertEqual(
                "cloudSchemaMigrationPlaybook",
                blockedJoinResult.RootElement.GetProperty("schemaMigrationPlaybook").GetProperty("planType").GetString());
            AssertEqual(
                "clientUpgradeRequired",
                blockedJoinResult.RootElement.GetProperty("schemaMigrationPlaybook").GetProperty("classification").GetString());
            AssertFalse(blockedJoinResult.RootElement.GetProperty("schemaMigrationPlaybook").GetProperty("requiresProviderBackup").GetBoolean());
            AssertEqual(
                "recoverySnapshotRound",
                blockedJoinResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("planType").GetString());
            AssertTrue(blockedJoinResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("completed").GetBoolean());
            AssertEqual(
                "upgradeClient",
                blockedJoinResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("clientAction").GetString());
            AssertFalse(blockedJoinResult.RootElement.GetProperty("recoverySnapshotRound").GetProperty("resultPlan").GetProperty("snapshotRequested").GetBoolean());
            AssertFalse(File.Exists(Path.Combine(cloudRoot, "Actro", "BrowserSync", "devices", "device-win-2.json")));
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
            if (Directory.Exists(cloudRoot))
            {
                Directory.Delete(cloudRoot, recursive: true);
            }
        }
    }),
    ("skips browser storage sync coordinator without credentials", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        try
        {
            var database = new BrowserStorageDatabase(databasePath);
            var transport = new FakeBrowserStorageSyncTransport("{}");
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, transport),
                new FakeBrowserStorageSyncCredentialsProvider(null));

            using var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(1400, 20, observedAtUnixSeconds: 1500));

            AssertFalse(result.RootElement.GetProperty("credentialsAvailable").GetBoolean());
            AssertEqual("credentialsUnavailable", result.RootElement.GetProperty("classification").GetString());
            AssertFalse(result.RootElement.GetProperty("shouldRetry").GetBoolean());
            AssertEqual("refreshCredentials", result.RootElement.GetProperty("clientAction").GetString());
            AssertEqual(
                "waitForCredentials",
                result.RootElement.GetProperty("statusPolicy").GetProperty("schedulerAction").GetString());
            AssertEqual(
                "refreshUserSession",
                result.RootElement.GetProperty("statusPolicy").GetProperty("credentialAction").GetString());
            AssertEqual(
                "waitForCredentials",
                result.RootElement.GetProperty("scheduleState").GetProperty("schedulerAction").GetString());
            AssertEqual(0, result.RootElement.GetProperty("scheduleState").GetProperty("nextRetryAttempt").GetInt32());
            AssertEqual(
                JsonValueKind.Null,
                result.RootElement.GetProperty("scheduleState").GetProperty("nextRunAtUnixSeconds").ValueKind);
            AssertTrue(result.RootElement.GetProperty("scheduleState").GetProperty("waitingForCredentials").GetBoolean());
            AssertEqual(null, transport.LastRequest);
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
        }
    }),
    ("runs browser storage sync coordinator with credentials", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        try
        {
            var database = new BrowserStorageDatabase(databasePath);
            var cycleResponseJson = ActriumCore.BuildBrowserStorageSyncCycleResponseJson(
                ActriumCore.LoadEmptyBrowserStorageSyncBatchJson("profile", "device-win", 1410),
                """
                {
                    "version": 1,
                    "storageSchemaVersion": 6,
                    "scope": "profile",
                    "deviceId": "device-win",
                    "syncedAtUnixSeconds": 1411,
                    "records": [],
                    "cursors": []
                }
                """);
            var transport = new FakeBrowserStorageSyncTransport(cycleResponseJson);
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, transport),
                new FakeBrowserStorageSyncCredentialsProvider(
                    new BrowserStorageSyncCredentials(
                        "http://127.0.0.1:8787/",
                        "token-win-coordinator",
                        "profile")));

            using var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(1412, 20, 3, 1512));

            AssertTrue(result.RootElement.GetProperty("credentialsAvailable").GetBoolean());
            AssertEqual("success", result.RootElement.GetProperty("classification").GetString());
            AssertEqual("Bearer token-win-coordinator", transport.LastRequest?.Headers["Authorization"]);
            AssertEqual(
                "idle",
                result.RootElement.GetProperty("statusPolicy").GetProperty("schedulerAction").GetString());
            AssertTrue(result.RootElement.GetProperty("statusPolicy").GetProperty("resetRetryAttempt").GetBoolean());
            AssertEqual(
                "idle",
                result.RootElement.GetProperty("scheduleState").GetProperty("schedulerAction").GetString());
            AssertEqual(0, result.RootElement.GetProperty("scheduleState").GetProperty("nextRetryAttempt").GetInt32());
            AssertEqual(
                JsonValueKind.Null,
                result.RootElement.GetProperty("scheduleState").GetProperty("nextRunAtUnixSeconds").ValueKind);
            AssertEqual(
                "success",
                result.RootElement.GetProperty("syncResult").GetProperty("classification").GetString());
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
        }
    }),
    ("schedules browser storage sync retry from status policy", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        try
        {
            var database = new BrowserStorageDatabase(databasePath);
            var transport = new FakeBrowserStorageSyncTransport("", statusCode: 503);
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, transport),
                new FakeBrowserStorageSyncCredentialsProvider(
                    new BrowserStorageSyncCredentials(
                        "http://127.0.0.1:8787/",
                        "token-win-retry",
                        "profile")));

            using var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(1420, 20, 2, 2000));

            AssertEqual("serverUnavailable", result.RootElement.GetProperty("classification").GetString());
            AssertEqual(
                "scheduleRetry",
                result.RootElement.GetProperty("statusPolicy").GetProperty("schedulerAction").GetString());
            AssertEqual(3, result.RootElement.GetProperty("scheduleState").GetProperty("nextRetryAttempt").GetInt32());
            AssertEqual(20, result.RootElement.GetProperty("scheduleState").GetProperty("nextRunDelaySeconds").GetInt32());
            AssertEqual(2020, result.RootElement.GetProperty("scheduleState").GetProperty("nextRunAtUnixSeconds").GetInt64());
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
        }
    }),
    ("browser storage sync scheduler consumes schedule state and resets after success", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        try
        {
            var database = new BrowserStorageDatabase(databasePath);
            var transport = new FakeBrowserStorageSyncTransport("", statusCode: 503);
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, transport),
                new FakeBrowserStorageSyncCredentialsProvider(
                    new BrowserStorageSyncCredentials(
                        "http://127.0.0.1:8787/",
                        "token-win-scheduler",
                        "profile")));
            using var scheduler = new BrowserStorageSyncScheduler(coordinator);

            await scheduler.RunNowAsync(1430, 20, 3000);
            var retrySnapshot = scheduler.Snapshot;
            AssertEqual("scheduleRetry", retrySnapshot.SchedulerAction);
            AssertEqual(1U, retrySnapshot.RetryAttempt);
            AssertEqual<uint?>(5U, retrySnapshot.NextRunDelaySeconds);
            AssertEqual<long?>(3005L, retrySnapshot.NextRunAtUnixSeconds);
            AssertTrue(retrySnapshot.PendingRunScheduled);

            using var retryStatus = JsonDocument.Parse(scheduler.StatusJson);
            AssertEqual("retryScheduled", retryStatus.RootElement.GetProperty("status").GetString());
            AssertEqual("serverUnavailable", retryStatus.RootElement.GetProperty("lastClassification").GetString());
            AssertTrue(retryStatus.RootElement.GetProperty("pendingRunScheduled").GetBoolean());

            scheduler.CancelPendingSync();

            transport.StatusCode = 200;
            transport.ResponseJson = ActriumCore.BuildBrowserStorageSyncCycleResponseJson(
                ActriumCore.LoadEmptyBrowserStorageSyncBatchJson("profile", "device-win", 1440),
                """
                {
                    "version": 1,
                    "storageSchemaVersion": 6,
                    "scope": "profile",
                    "deviceId": "device-win",
                    "syncedAtUnixSeconds": 1441,
                    "records": [],
                    "cursors": []
                }
                """);

            await scheduler.RunNowAsync(1442, 20, 3010);
            var successSnapshot = scheduler.Snapshot;
            AssertEqual("idle", successSnapshot.SchedulerAction);
            AssertEqual(0U, successSnapshot.RetryAttempt);
            AssertEqual<long?>(null, successSnapshot.NextRunAtUnixSeconds);
            AssertFalse(successSnapshot.PendingRunScheduled);

            using var successStatus = JsonDocument.Parse(scheduler.StatusJson);
            AssertEqual("idle", successStatus.RootElement.GetProperty("status").GetString());
            AssertEqual(0, successStatus.RootElement.GetProperty("retryAttempt").GetInt32());
            AssertFalse(successStatus.RootElement.GetProperty("pendingRunScheduled").GetBoolean());
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
        }
    }),
    ("persists browser sync provider settings", () =>
    {
        var filePath = CreateTempPath();
        var mintedPath = CreateTempPath();
        try
        {
            var store = new BrowserSyncProviderSettingsStore(filePath);

            // First load mints the durable device identity and persists it
            // immediately so the identity survives restarts and disconnects.
            var created = store.Load();
            AssertEqual(1, created.Version);
            AssertEqual(null, created.ProviderKind);
            AssertEqual(null, created.LocalFolderRootPath);
            AssertEqual("default", created.Scope);
            AssertTrue(Guid.TryParse(created.DeviceId, out _));
            AssertEqual(null, created.MembershipJoinedAtUnixSeconds);
            // The shared Rust normalization stamps the derived configured flag:
            // a fresh store has no provider, so it reads unconfigured.
            AssertFalse(created.Configured);
            AssertTrue(File.Exists(filePath));

            // The minted id is durable: every later load returns the same one.
            var deviceId = created.DeviceId;

            var root = CreateTempDirectoryPath();
            store.Save(store.CreateSnapshot("localFolder", $" {root} ", " profile "));
            var connected = store.Load();
            AssertEqual("localFolder", connected.ProviderKind);
            AssertEqual(root, connected.LocalFolderRootPath);
            AssertEqual("profile", connected.Scope);
            AssertEqual(deviceId, connected.DeviceId);
            AssertEqual(null, connected.MembershipJoinedAtUnixSeconds);
            // A local folder with an absolute root reads configured.
            AssertTrue(connected.Configured);

            // The membership marker round-trips and clears without touching
            // the rest of the snapshot.
            store.SaveMembershipJoined(1900);
            AssertEqual(1900L, store.Load().MembershipJoinedAtUnixSeconds);
            store.ClearMembershipMarker();
            AssertEqual(null, store.Load().MembershipJoinedAtUnixSeconds);

            // A relative local-folder root would resolve against the process
            // working directory: it rejects to "not configured", and a marker
            // cannot survive without a configured provider.
            store.Save(store.CreateSnapshot(
                "localFolder",
                "relative/sync-root",
                membershipJoinedAtUnixSeconds: 1905));
            var relative = store.Load();
            AssertEqual(null, relative.LocalFolderRootPath);
            AssertEqual(null, relative.MembershipJoinedAtUnixSeconds);
            AssertFalse(relative.Configured);

            // Unknown provider kinds are contract drift and reject to null.
            store.Save(store.CreateSnapshot("magicDrive", root));
            AssertEqual(null, store.Load().ProviderKind);
            AssertFalse(store.Load().Configured);

            // Disconnect clears the provider fields and the membership marker
            // but keeps the durable device id, so reconnecting the same folder
            // resumes the same device membership.
            store.Save(store.CreateSnapshot("localFolder", root));
            store.SaveMembershipJoined(1910);
            var disconnected = store.Disconnect();
            AssertEqual(null, disconnected.ProviderKind);
            AssertEqual(null, disconnected.LocalFolderRootPath);
            AssertEqual(null, disconnected.MembershipJoinedAtUnixSeconds);
            AssertEqual(deviceId, disconnected.DeviceId);
            AssertFalse(disconnected.Configured);

            // A separate store file mints its own independent device id.
            var minted = new BrowserSyncProviderSettingsStore(mintedPath).Load();
            AssertTrue(Guid.TryParse(minted.DeviceId, out _));
            AssertFalse(string.Equals(deviceId, minted.DeviceId, StringComparison.Ordinal));
        }
        finally
        {
            File.Delete(filePath);
            File.Delete(mintedPath);
        }

        return Task.CompletedTask;
    }),
    ("plans browser sync provider connection routing", () =>
    {
        var root = CreateTempDirectoryPath();
        var joined = new BrowserSyncProviderSettingsSnapshot(
            1, "localFolder", root, "profile", "device-win", 1900, 1901, Configured: true);

        // Cold start with the persisted membership marker: the Rust contract
        // fills the localFolder connection constants and routes to the cycle
        // round with no membership write.
        var cyclePlan = BrowserSyncProviderConnectionPlanner.Plan(joined, null, 0, 2000);
        AssertEqual(BrowserSyncProviderRouting.RunLocalFolderCycle, cyclePlan.Routing);
        AssertEqual("cycle", cyclePlan.ConnectionPolicy?["routingToken"]?.GetValue<string>());
        AssertEqual("ready", cyclePlan.ConnectionPolicy?["classification"]?.GetValue<string>());
        // The contract, not the planner, fills the membership status from the
        // marker flag the native side marshals.
        AssertEqual("active", cyclePlan.ConnectionPolicy?["membershipStatus"]?.GetValue<string>());
        AssertEqual("localFolder", cyclePlan.ConnectionPolicy?["providerKind"]?.GetValue<string>());
        AssertTrue(cyclePlan.ProviderSnapshot?["membershipMarkerPresent"]?.GetValue<bool>() ?? false);

        // Cold start without the marker: the membership join round runs first.
        var fresh = joined with { MembershipJoinedAtUnixSeconds = null };
        var membershipPlan = BrowserSyncProviderConnectionPlanner.Plan(fresh, null, 0, 2001);
        AssertEqual(BrowserSyncProviderRouting.RunLocalFolderMembership, membershipPlan.Routing);
        AssertEqual("membership", membershipPlan.ConnectionPolicy?["routingToken"]?.GetValue<string>());
        AssertEqual(
            "membershipRequired",
            membershipPlan.ConnectionPolicy?["classification"]?.GetValue<string>());
        AssertTrue(membershipPlan.ConnectionPolicy?["shouldAttemptMembership"]?.GetValue<bool>() ?? false);

        // A storage-scoped round classification is folded by the contract into
        // the storage error kind and blocks with the folder user action; the
        // planner marshals the raw classification untouched.
        var storagePlan = BrowserSyncProviderConnectionPlanner.Plan(joined, "storageSetupRequired", 0, 2002);
        AssertEqual(BrowserSyncProviderRouting.Blocked, storagePlan.Routing);
        AssertEqual("blocked", storagePlan.ConnectionPolicy?["routingToken"]?.GetValue<string>());
        AssertEqual(
            "storageSetupRequired",
            storagePlan.ConnectionPolicy?["classification"]?.GetValue<string>());
        AssertEqual(
            "chooseProviderFolder",
            storagePlan.ConnectionPolicy?["userAction"]?.GetValue<string>());
        AssertEqual(
            "storageSetupRequired",
            storagePlan.ProviderSnapshot?["providerRoundClassification"]?.GetValue<string>());

        // A transient outage schedules a retry instead of parking on the user.
        var retryPlan = BrowserSyncProviderConnectionPlanner.Plan(joined, "providerUnavailable", 1, 2003);
        AssertEqual(BrowserSyncProviderRouting.Blocked, retryPlan.Routing);
        AssertEqual(
            "providerUnavailable",
            retryPlan.ConnectionPolicy?["classification"]?.GetValue<string>());
        AssertEqual(
            "scheduleRetry",
            retryPlan.ConnectionPolicy?["schedulerAction"]?.GetValue<string>());

        // Unconfigured settings short-circuit without a policy call.
        var unconfiguredPlan = BrowserSyncProviderConnectionPlanner.Plan(
            joined with { ProviderKind = null, Configured = false }, null, 0, 2004);
        AssertEqual(BrowserSyncProviderRouting.NotConfigured, unconfiguredPlan.Routing);
        AssertEqual(null, unconfiguredPlan.ConnectionPolicy);
        AssertEqual(
            BrowserSyncProviderRouting.NotConfigured,
            BrowserSyncProviderConnectionPlanner.Plan(null, null, 0, 2005).Routing);
        AssertEqual(
            BrowserSyncProviderRouting.NotConfigured,
            BrowserSyncProviderConnectionPlanner.Plan(
                joined with { LocalFolderRootPath = null, Configured = false }, null, 0, 2006).Routing);

        // A configured cloud provider cannot run yet and blocks on connect.
        var cloudPlan = BrowserSyncProviderConnectionPlanner.Plan(
            new BrowserSyncProviderSettingsSnapshot(
                1, "googleDrive", null, "profile", "device-win", null, 1901, Configured: true),
            null,
            0,
            2007);
        AssertEqual(BrowserSyncProviderRouting.Blocked, cloudPlan.Routing);
        AssertEqual(
            "signInRequired",
            cloudPlan.ConnectionPolicy?["classification"]?.GetValue<string>());

        return Task.CompletedTask;
    }),
    ("translates blocked provider connection policy into scheduler state", () =>
    {
        var root = CreateTempDirectoryPath();
        var joined = new BrowserSyncProviderSettingsSnapshot(
            1, "localFolder", root, "profile", "device-win", 1900, 1901, Configured: true);

        // The Rust connection contract emits the blocked-case scheduleState
        // alongside the policy: a storage block parks on the user with no
        // retry delay.
        var storagePlan = BrowserSyncProviderConnectionPlanner.Plan(joined, "storageSetupRequired", 2, 2100);
        var parked = storagePlan.ConnectionPolicy?["blockedScheduleState"]?.AsObject();
        AssertTrue(parked is not null);
        AssertEqual("cloudProviderConnectionScheduleState", parked!["planType"]?.GetValue<string>());
        AssertEqual("waitForProviderStorage", parked["schedulerAction"]?.GetValue<string>());
        AssertEqual("storageSetupRequired", parked["classification"]?.GetValue<string>());
        AssertTrue(parked["requiresUserAction"]?.GetValue<bool>() ?? false);
        AssertEqual("chooseProviderFolder", parked["userAction"]?.GetValue<string>());
        AssertFalse(parked["waitingForCredentials"]?.GetValue<bool>() ?? true);
        AssertFalse(parked["resetRetryAttempt"]?.GetValue<bool>() ?? true);
        AssertTrue(parked["nextRunDelaySeconds"] is null);
        AssertTrue(parked["nextRetryAttempt"] is null);

        // A retryable outage schedules the next attempt with the policy's
        // backoff delay and the incremented retry attempt.
        var retryPlan = BrowserSyncProviderConnectionPlanner.Plan(joined, "providerUnavailable", 1, 2101);
        var retry = retryPlan.ConnectionPolicy?["blockedScheduleState"]?.AsObject();
        AssertTrue(retry is not null);
        AssertEqual("scheduleRetry", retry!["schedulerAction"]?.GetValue<string>());
        AssertEqual(10U, retry["nextRunDelaySeconds"]?.GetValue<uint>());
        AssertEqual(2111L, retry["nextRunAtUnixSeconds"]?.GetValue<long>());
        AssertEqual(2U, retry["nextRetryAttempt"]?.GetValue<uint>());
        AssertFalse(retry["requiresUserAction"]?.GetValue<bool>() ?? true);
        AssertFalse(retry["waitingForCredentials"]?.GetValue<bool>() ?? true);

        return Task.CompletedTask;
    }),
    ("routes browser sync coordinator through the provider connection", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        var providerPath = CreateTempPath();
        var cloudRoot = CreateTempDirectoryPath();
        try
        {
            var providerStore = new BrowserSyncProviderSettingsStore(providerPath);
            providerStore.Save(providerStore.CreateSnapshot("localFolder", cloudRoot, "profile"));
            // The store owns the durable device identity; capture the minted
            // id so the per-device document filename can be asserted below.
            var deviceId = providerStore.Load().DeviceId;
            AssertTrue(Guid.TryParse(deviceId, out _));

            var database = new BrowserStorageDatabase(databasePath);
            database.UpsertHistoryItem(new BrowserHistoryItemSnapshot(
                "Provider Route",
                "https://example.com/provider-route",
                2200,
                1));
            var transport = new FakeBrowserStorageSyncTransport("{}");
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, transport),
                new FakeBrowserStorageSyncCredentialsProvider(null),
                providerStore);

            // Cold start: no provider round has run, so no diagnostics
            // summary exists for the settings dialog yet.
            AssertEqual(null, coordinator.LastProviderRoundDiagnosticsJson);

            // First run: no persisted marker, so membership joins first and
            // the cycle round runs in the same call; the cycle envelope's
            // cloud scheduleState is lifted to the top level.
            using (var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(
                2210, 20, observedAtUnixSeconds: 2210)))
            {
                AssertEqual("cloudLocalFolderCycle", result.RootElement.GetProperty("endpointType").GetString());
                AssertTrue(result.RootElement.GetProperty("credentialsAvailable").GetBoolean());
                AssertEqual("localFolder", result.RootElement.GetProperty("providerKind").GetString());
                AssertEqual("success", result.RootElement.GetProperty("classification").GetString());
                AssertEqual(
                    "cloudCycleScheduleState",
                    result.RootElement.GetProperty("scheduleState").GetProperty("planType").GetString());
                AssertEqual(
                    "cloudCycleStatusPolicy",
                    result.RootElement.GetProperty("statusPolicy").GetProperty("planType").GetString());
                AssertEqual(
                    "cloudLocalFolderCycle",
                    result.RootElement.GetProperty("syncResult").GetProperty("endpointType").GetString());
                AssertTrue(result.RootElement.GetProperty("syncResult")
                    .GetProperty("applyResult").GetProperty("ackApplied").GetBoolean());
            }

            AssertEqual(2210L, providerStore.Load().MembershipJoinedAtUnixSeconds);
            AssertTrue(File.Exists(Path.Combine(
                cloudRoot, "Actro", "BrowserSync", "devices", $"{deviceId}.json")));

            // The coordinator keeps the last executed round's diagnostics
            // summary in memory (here the cycle that followed the join) for
            // the settings dialog's collapsible diagnostics detail.
            using (var summary = JsonDocument.Parse(coordinator.LastProviderRoundDiagnosticsJson!))
            {
                AssertEqual(
                    "cloudLocalFolderCycle",
                    summary.RootElement.GetProperty("endpointType").GetString());
                AssertEqual("success", summary.RootElement.GetProperty("classification").GetString());
                AssertEqual(
                    "cloudProviderDiagnostics",
                    summary.RootElement.GetProperty("providerDiagnostics").GetProperty("planType").GetString());
                AssertEqual(
                    JsonValueKind.Null,
                    summary.RootElement.GetProperty("providerErrorClassification").ValueKind);
            }

            // Second run: the marker routes straight to the cycle round and
            // the membership document is not rewritten.
            using (var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(
                2220, 20, observedAtUnixSeconds: 2220)))
            {
                AssertEqual("cloudLocalFolderCycle", result.RootElement.GetProperty("endpointType").GetString());
                AssertEqual("success", result.RootElement.GetProperty("classification").GetString());
            }

            AssertEqual(2210L, providerStore.Load().MembershipJoinedAtUnixSeconds);

            // The reference server transport never ran while the provider
            // connection owned the cycles.
            AssertEqual(null, transport.LastRequest);

            // Disconnect keeps the durable device id and falls through to the
            // endpoint branch, whose result is exactly today's
            // credentials-unavailable shape.
            providerStore.Disconnect();
            AssertEqual(deviceId, providerStore.Load().DeviceId);
            using (var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(
                2230, 20, observedAtUnixSeconds: 2230)))
            {
                AssertEqual("syncCycle", result.RootElement.GetProperty("endpointType").GetString());
                AssertFalse(result.RootElement.GetProperty("credentialsAvailable").GetBoolean());
                AssertEqual("credentialsUnavailable", result.RootElement.GetProperty("classification").GetString());
                AssertEqual("refreshCredentials", result.RootElement.GetProperty("clientAction").GetString());
                AssertEqual(
                    "waitForCredentials",
                    result.RootElement.GetProperty("scheduleState").GetProperty("schedulerAction").GetString());
                AssertTrue(result.RootElement.GetProperty("scheduleState").GetProperty("waitingForCredentials").GetBoolean());
            }

            AssertEqual(null, transport.LastRequest);
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
            File.Delete(providerPath);
            if (Directory.Exists(cloudRoot))
            {
                Directory.Delete(cloudRoot, recursive: true);
            }
        }
    }),
    ("shapes blocked browser sync provider coordinator results", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        var providerPath = CreateTempPath();
        try
        {
            var providerStore = new BrowserSyncProviderSettingsStore(providerPath);
            providerStore.Save(providerStore.CreateSnapshot("googleDrive", null, "profile"));

            var database = new BrowserStorageDatabase(databasePath);
            var transport = new FakeBrowserStorageSyncTransport("{}");
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, transport),
                new FakeBrowserStorageSyncCredentialsProvider(null),
                providerStore);

            // No round runs on the Blocked routing: the scheduleState is the
            // planner's synthesized translation of the connection policy.
            using var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(
                2300, 20, 4, 2300));

            AssertEqual("cloudProviderConnection", result.RootElement.GetProperty("endpointType").GetString());
            AssertTrue(result.RootElement.GetProperty("credentialsAvailable").GetBoolean());
            AssertEqual("googleDrive", result.RootElement.GetProperty("providerKind").GetString());
            AssertEqual("signInRequired", result.RootElement.GetProperty("classification").GetString());
            AssertEqual("connectProvider", result.RootElement.GetProperty("clientAction").GetString());
            AssertEqual(JsonValueKind.Null, result.RootElement.GetProperty("syncResult").ValueKind);
            AssertEqual(
                "cloudProviderConnectionStatusPolicy",
                result.RootElement.GetProperty("statusPolicy").GetProperty("planType").GetString());
            var scheduleState = result.RootElement.GetProperty("scheduleState");
            AssertEqual(
                "cloudProviderConnectionScheduleState",
                scheduleState.GetProperty("planType").GetString());
            AssertEqual("waitForProviderCredentials", scheduleState.GetProperty("schedulerAction").GetString());
            AssertTrue(scheduleState.GetProperty("requiresUserAction").GetBoolean());
            AssertFalse(scheduleState.GetProperty("waitingForCredentials").GetBoolean());
            AssertEqual("connectProvider", scheduleState.GetProperty("userAction").GetString());
            AssertEqual(null, transport.LastRequest);
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
            File.Delete(providerPath);
        }
    }),
    ("browser sync scheduler consumes cloud and blocked provider schedule states", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        var seedDatabasePath = CreateTempDatabasePath();
        var providerPath = CreateTempPath();
        var blockedProviderPath = CreateTempPath();
        var cloudRoot = CreateTempDirectoryPath();
        try
        {
            var providerStore = new BrowserSyncProviderSettingsStore(providerPath);
            providerStore.Save(providerStore.CreateSnapshot("localFolder", cloudRoot, "profile"));

            var database = new BrowserStorageDatabase(databasePath);
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, new FakeBrowserStorageSyncTransport("{}")),
                new FakeBrowserStorageSyncCredentialsProvider(null),
                providerStore);

            // A successful local-folder cycle: the scheduler consumes the
            // cloud scheduleState and settles idle with nothing pending.
            using (var scheduler = new BrowserStorageSyncScheduler(coordinator))
            {
                await scheduler.RunNowAsync(2400, 20, 2400);
                var snapshot = scheduler.Snapshot;
                AssertEqual("idle", snapshot.SchedulerAction);
                AssertEqual(0U, snapshot.RetryAttempt);
                AssertFalse(snapshot.PendingRunScheduled);
                AssertFalse(snapshot.RequiresUserAction);
                AssertFalse(snapshot.WaitingForCredentials);

                using var status = JsonDocument.Parse(scheduler.StatusJson);
                AssertEqual("idle", status.RootElement.GetProperty("status").GetString());
                AssertEqual("success", status.RootElement.GetProperty("lastClassification").GetString());
            }

            // A cloud membership round blocked by a newer store schema: the
            // round's own cloud scheduleState parks the scheduler on the
            // user, and the membership marker is not persisted.
            var manifestPath = Path.Combine(cloudRoot, "Actro", "BrowserSync", "manifest.json");
            var manifest = JsonNode.Parse(File.ReadAllText(manifestPath))!.AsObject();
            manifest["storageSchemaVersion"] = BrowserStorageDatabase.SchemaVersion + 1;
            File.WriteAllText(manifestPath, manifest.ToJsonString());

            var freshProviderPath = CreateTempPath();
            try
            {
                var freshProviderStore = new BrowserSyncProviderSettingsStore(freshProviderPath);
                freshProviderStore.Save(freshProviderStore.CreateSnapshot("localFolder", cloudRoot, "profile"));
                var seedDatabase = new BrowserStorageDatabase(seedDatabasePath);
                var blockedMembershipCoordinator = new BrowserStorageSyncCoordinator(
                    new BrowserStorageSyncClient(seedDatabase, new FakeBrowserStorageSyncTransport("{}")),
                    new FakeBrowserStorageSyncCredentialsProvider(null),
                    freshProviderStore);
                using var scheduler = new BrowserStorageSyncScheduler(blockedMembershipCoordinator);

                using (var result = JsonDocument.Parse(await scheduler.RunNowAsync(2410, 20, 2410)))
                {
                    AssertEqual(
                        "cloudLocalFolderMembership",
                        result.RootElement.GetProperty("endpointType").GetString());
                    AssertEqual(
                        "clientUpgradeRequired",
                        result.RootElement.GetProperty("classification").GetString());
                    AssertEqual(
                        "cloudMembershipScheduleState",
                        result.RootElement.GetProperty("scheduleState").GetProperty("planType").GetString());
                }

                var snapshot = scheduler.Snapshot;
                AssertTrue(snapshot.RequiresUserAction);
                AssertFalse(snapshot.PendingRunScheduled);
                AssertFalse(snapshot.WaitingForCredentials);
                AssertEqual(null, freshProviderStore.Load().MembershipJoinedAtUnixSeconds);

                using var status = JsonDocument.Parse(scheduler.StatusJson);
                AssertEqual("requiresUserAction", status.RootElement.GetProperty("status").GetString());
                AssertEqual(
                    "clientUpgradeRequired",
                    status.RootElement.GetProperty("lastClassification").GetString());
            }
            finally
            {
                File.Delete(freshProviderPath);
            }

            // A blocked provider connection: the scheduler consumes the
            // synthesized scheduleState and parks on the user as well.
            var blockedProviderStore = new BrowserSyncProviderSettingsStore(blockedProviderPath);
            blockedProviderStore.Save(blockedProviderStore.CreateSnapshot("oneDrive", null, "profile"));
            var blockedCoordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, new FakeBrowserStorageSyncTransport("{}")),
                new FakeBrowserStorageSyncCredentialsProvider(null),
                blockedProviderStore);
            using (var scheduler = new BrowserStorageSyncScheduler(blockedCoordinator))
            {
                await scheduler.RunNowAsync(2420, 20, 2420);
                var snapshot = scheduler.Snapshot;
                AssertTrue(snapshot.RequiresUserAction);
                AssertFalse(snapshot.WaitingForCredentials);
                AssertFalse(snapshot.PendingRunScheduled);

                using var status = JsonDocument.Parse(scheduler.StatusJson);
                AssertEqual("requiresUserAction", status.RootElement.GetProperty("status").GetString());
                AssertEqual(
                    "signInRequired",
                    status.RootElement.GetProperty("lastClassification").GetString());
            }
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
            DeleteDatabaseFiles(seedDatabasePath);
            File.Delete(providerPath);
            File.Delete(blockedProviderPath);
            if (Directory.Exists(cloudRoot))
            {
                Directory.Delete(cloudRoot, recursive: true);
            }
        }
    }),
    ("formats browser sync status for product UI", () =>
    {
        AssertEqual(
            "Browser data sync retry scheduled in 5s (last result: server unavailable)",
            BrowserSyncStatusPolicy.FormatStatusJson(
                """
                {
                    "status": "retryScheduled",
                    "nextRunDelaySeconds": 5,
                    "lastClassification": "serverUnavailable"
                }
                """));
        // No provider configured and no usable endpoint session: the round
        // classifies credentialsUnavailable, which the product UI must read
        // as "not configured", not the endpoint-era "needs sign-in".
        AssertEqual(
            "Browser data sync is not configured",
            BrowserSyncStatusPolicy.FormatStatusJson(
                """
                {
                    "status": "waitingForCredentials",
                    "lastClassification": "credentialsUnavailable"
                }
                """));
        // The remaining "needs sign-in" case is the dev endpoint path
        // reporting authRequired, which also lands on waitingForCredentials
        // but with a different classification (and, unlike credentialsUnavailable,
        // still appends the raw classification tail).
        AssertEqual(
            "Browser data sync needs sign-in (last result: authRequired)",
            BrowserSyncStatusPolicy.FormatStatusJson(
                """
                {
                    "status": "waitingForCredentials",
                    "lastClassification": "authRequired"
                }
                """));
        AssertEqual(
            "Browser data sync requires an app update",
            BrowserSyncStatusPolicy.FormatStatusJson(
                """
                {
                    "status": "requiresUserAction",
                    "lastClassification": "clientUpgradeRequired"
                }
                """));
        AssertEqual(
            BrowserSyncStatusPolicy.UnavailableStatus,
            BrowserSyncStatusPolicy.FormatStatusJson("{"));
        return Task.CompletedTask;
    }),
    ("gates browser sync folder acceptance through preflight", () =>
    {
        var cloudRoot = CreateTempDirectoryPath();
        Directory.CreateDirectory(cloudRoot);
        try
        {
            var capabilityJson =
                ActriumCore.BuildBrowserStorageSyncCloudLocalFolderCapabilityPreflightJson(2500);
            var adapterPlanJson = ActriumCore.BuildBrowserStorageSyncCloudProviderAdapterPlanJson(
                ActriumCore.LoadBrowserStorageSyncCloudLocalFolderCapabilitiesJson(),
                2500);
            var compatibilityJson =
                ActriumCore.BuildBrowserStorageSyncCloudLocalFolderCompatibilityPreflightJson(
                    cloudRoot,
                    2500);

            // Full pipeline over an empty, writable folder: accepted.
            var accepted = BrowserSyncFolderPreflight.Evaluate(
                true, true, capabilityJson, adapterPlanJson, compatibilityJson);
            AssertTrue(accepted.Accept);
            AssertEqual(null, accepted.BlockedReasonKey);
            AssertEqual(string.Empty, accepted.DetailText);

            // Platform probe failures block before any contract evaluation.
            var missing = BrowserSyncFolderPreflight.Evaluate(
                false, false, capabilityJson, adapterPlanJson, compatibilityJson);
            AssertFalse(missing.Accept);
            AssertEqual(
                BrowserSyncFolderPreflight.FolderMissingReason,
                missing.BlockedReasonKey);
            var readOnly = BrowserSyncFolderPreflight.Evaluate(
                true, false, capabilityJson, adapterPlanJson, compatibilityJson);
            AssertEqual(
                BrowserSyncFolderPreflight.FolderNotWritableReason,
                readOnly.BlockedReasonKey);

            // A blocking capability preflight surfaces its classification.
            var capabilityBlocked = BrowserSyncFolderPreflight.Evaluate(
                true,
                true,
                """
                {
                    "planType": "cloudStoreCapabilityPreflight",
                    "classification": "providerSetupRequired",
                    "shouldAllowSync": false,
                    "shouldBlockSync": true
                }
                """,
                adapterPlanJson,
                compatibilityJson);
            AssertEqual(
                BrowserSyncFolderPreflight.CapabilityBlockedReason,
                capabilityBlocked.BlockedReasonKey);
            AssertEqual("providerSetupRequired", capabilityBlocked.DetailText);

            // A wrong object-space root blocks through the real Rust adapter
            // plan and surfaces the rootPathAction as the thing to fix.
            var wrongRootAdapterPlanJson = ActriumCore.BuildBrowserStorageSyncCloudProviderAdapterPlanJson(
                """
                {
                    "providerKind": "localFolder",
                    "rootPath": "Wrong/BrowserSync",
                    "revisionKind": "contentHash",
                    "supportsPrefixList": true,
                    "supportsPagedList": true,
                    "supportsConditionalWrite": true,
                    "supportsConditionalDelete": true,
                    "supportsReadIfChanged": true,
                    "supportsAtomicRename": false,
                    "supportsAppFolder": true,
                    "backgroundSync": "platformScheduled",
                    "conflictResolution": "optimisticRevision",
                    "maxObjectBytes": 8388608,
                    "maxPageSize": 1000
                }
                """,
                2501);
            var adapterBlocked = BrowserSyncFolderPreflight.Evaluate(
                true, true, capabilityJson, wrongRootAdapterPlanJson, compatibilityJson);
            AssertEqual(
                BrowserSyncFolderPreflight.AdapterBlockedReason,
                adapterBlocked.BlockedReasonKey);
            AssertEqual("configureActroBrowserSyncRoot", adapterBlocked.DetailText);

            // A cloud store written by a newer schema blocks acceptance with
            // the compatibility policy's user action as the error detail.
            var manifestDirectory = Path.Combine(cloudRoot, "Actro", "BrowserSync");
            Directory.CreateDirectory(manifestDirectory);
            var manifest = JsonNode.Parse(ActriumCore.BuildBrowserStorageSyncCloudDefaultManifestJson(
                "profile", "device-win-preflight", 2502))!.AsObject();
            manifest["storageSchemaVersion"] = BrowserStorageDatabase.SchemaVersion + 1;
            File.WriteAllText(Path.Combine(manifestDirectory, "manifest.json"), manifest.ToJsonString());
            var upgradeCompatibilityJson =
                ActriumCore.BuildBrowserStorageSyncCloudLocalFolderCompatibilityPreflightJson(
                    cloudRoot,
                    2503);
            using (var upgradePlan = JsonDocument.Parse(upgradeCompatibilityJson))
            {
                AssertEqual(
                    "clientUpgradeRequired",
                    upgradePlan.RootElement.GetProperty("classification").GetString());
            }

            var compatibilityBlocked = BrowserSyncFolderPreflight.Evaluate(
                true, true, capabilityJson, adapterPlanJson, upgradeCompatibilityJson);
            AssertEqual(
                BrowserSyncFolderPreflight.CompatibilityBlockedReason,
                compatibilityBlocked.BlockedReasonKey);
            AssertEqual("upgradeClient", compatibilityBlocked.DetailText);

            // An invalid compatibility outcome (the Rust helper returns
            // "null" for an unusable root) blocks acceptance too.
            var invalidCompatibility = BrowserSyncFolderPreflight.Evaluate(
                true,
                true,
                capabilityJson,
                adapterPlanJson,
                ActriumCore.BuildBrowserStorageSyncCloudLocalFolderCompatibilityPreflightJson(
                    string.Empty,
                    2504));
            AssertFalse(invalidCompatibility.Accept);
            AssertEqual(
                BrowserSyncFolderPreflight.CompatibilityBlockedReason,
                invalidCompatibility.BlockedReasonKey);

            // Every blocked reason resolves through the string table, so the
            // dialog never renders a raw reason token as the error line.
            foreach (var reasonKey in new[]
                     {
                         BrowserSyncFolderPreflight.FolderMissingReason,
                         BrowserSyncFolderPreflight.FolderNotWritableReason,
                         BrowserSyncFolderPreflight.CapabilityBlockedReason,
                         BrowserSyncFolderPreflight.AdapterBlockedReason,
                         BrowserSyncFolderPreflight.CompatibilityBlockedReason,
                     })
            {
                AssertTrue(BrowserStrings.All.ContainsKey(
                    $"dialog.syncSettings.folderBlocked.{reasonKey}"));
            }
        }
        finally
        {
            if (Directory.Exists(cloudRoot))
            {
                Directory.Delete(cloudRoot, recursive: true);
            }
        }

        return Task.CompletedTask;
    }),
    ("formats browser sync provider connection status for the settings dialog", () =>
    {
        // Every classification the Rust connection contract can emit has a
        // mapped display string, so contract growth fails here instead of
        // leaking raw tokens into the dialog by default.
        using (var contract = JsonDocument.Parse(
            ActriumCore.LoadBrowserStorageSyncCloudProviderConnectionContractJson()))
        {
            foreach (var classification in contract.RootElement
                .GetProperty("classifications").EnumerateArray())
            {
                var token = classification.GetString()!;
                var key = $"status.syncProvider.{token}";
                AssertTrue(BrowserStrings.All.ContainsKey(key));
                AssertEqual(
                    BrowserStrings.Get(key),
                    BrowserSyncProviderStatusFormatter.Format(token, "none"));
            }
        }

        // Every user action the contract's action table names resolves
        // through the string table as well.
        foreach (var action in new[]
                 {
                     "chooseSyncProvider",
                     "connectProvider",
                     "reconnectProvider",
                     "chooseProviderFolder",
                     "freeCloudStorageOrReduceRetention",
                     "reportProviderIssue",
                     "recoverCloudData",
                     "reviewSyncStatus",
                 })
        {
            AssertTrue(BrowserStrings.All.ContainsKey($"status.syncProvider.action.{action}"));
        }

        // The user action is appended only when the policy demands one.
        AssertEqual("Connected", BrowserSyncProviderStatusFormatter.Format("ready", "none"));
        AssertEqual("Connected", BrowserSyncProviderStatusFormatter.Format("ready", string.Empty));
        AssertEqual(
            "Sync folder setup required (choose a sync folder)",
            BrowserSyncProviderStatusFormatter.Format("storageSetupRequired", "chooseProviderFolder"));

        // Unknown tokens fall back to the raw contract token instead of
        // throwing or rendering a string-table key.
        AssertEqual(
            "mysteryState",
            BrowserSyncProviderStatusFormatter.Format("mysteryState", "none"));
        AssertEqual(
            "mysteryState (mysteryAction)",
            BrowserSyncProviderStatusFormatter.Format("mysteryState", "mysteryAction"));

        // Explicit non-policy states: not configured, and the truthful
        // reference-server row shown when only an endpoint session exists.
        AssertEqual("Not configured", BrowserSyncProviderStatusFormatter.FormatNotConfigured());
        AssertEqual(
            "Reference server connection active (development)",
            BrowserSyncProviderStatusFormatter.FormatReferenceServerActive());
        AssertEqual(
            BrowserSyncProviderStatusFormatter.FormatNotConfigured(),
            BrowserSyncProviderStatusFormatter.FormatConnectionPolicy(null));
        AssertEqual(
            BrowserSyncProviderStatusFormatter.FormatNotConfigured(),
            BrowserSyncProviderStatusFormatter.Format(null, null));

        // Through the real Rust policy: a joined local-folder connection
        // renders as connected, the same plan the coordinator acts on.
        var plan = BrowserSyncProviderConnectionPlanner.Plan(
            new BrowserSyncProviderSettingsSnapshot(
                1, "localFolder", CreateTempDirectoryPath(), "profile", "device-win", 2600, 2601, Configured: true),
            null,
            0,
            2602);
        AssertEqual(
            "Connected",
            BrowserSyncProviderStatusFormatter.FormatConnectionPolicy(plan.ConnectionPolicy));

        return Task.CompletedTask;
    }),
    ("formats provider sync diagnostics from local-folder round envelopes", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        var cloudRoot = CreateTempDirectoryPath();
        try
        {
            var database = new BrowserStorageDatabase(databasePath);
            var client = new BrowserStorageSyncClient(database);
            database.UpsertHistoryItem(new BrowserHistoryItemSnapshot(
                "Diagnostics Local Folder",
                "https://example.com/diagnostics-local-folder",
                3100,
                1));

            // Healthy cycle: the envelope embeds the Rust diagnostics summary
            // and a null error classification (no failed operations), so the
            // formatter renders the summary section only.
            using (var healthy = JsonDocument.Parse(await client.RunLocalFolderSyncCycleAsync(
                cloudRoot,
                "profile",
                "device-win",
                3100,
                20,
                observedAtUnixSeconds: 3100)))
            {
                AssertEqual("success", healthy.RootElement.GetProperty("classification").GetString());
                AssertEqual(
                    JsonValueKind.Null,
                    healthy.RootElement.GetProperty("providerErrorClassification").ValueKind);
                var healthyText = BrowserSyncProviderDiagnosticsFormatter.FormatFromJson(
                    healthy.RootElement.GetRawText());
                AssertTrue(healthyText.StartsWith("Provider diagnostics", StringComparison.Ordinal));
                AssertTrue(healthyText.Contains("  Classification: ready", StringComparison.Ordinal));
                AssertTrue(healthyText.Contains("  Sync allowed: yes", StringComparison.Ordinal));
                AssertFalse(healthyText.Contains("Provider errors", StringComparison.Ordinal));
            }

            // Blocked cycle (cloud schema bumped past this client): the same
            // fixture as the local-folder client case; the formatter surfaces
            // the blocking classification and its user action readably.
            var manifestPath = Path.Combine(cloudRoot, "Actro", "BrowserSync", "manifest.json");
            var manifest = JsonNode.Parse(File.ReadAllText(manifestPath))!.AsObject();
            manifest["storageSchemaVersion"] = BrowserStorageDatabase.SchemaVersion + 1;
            File.WriteAllText(manifestPath, manifest.ToJsonString());

            using (var blocked = JsonDocument.Parse(await client.RunLocalFolderSyncCycleAsync(
                cloudRoot,
                "profile",
                "device-win",
                3110,
                20,
                observedAtUnixSeconds: 3110)))
            {
                AssertEqual("clientUpgradeRequired", blocked.RootElement.GetProperty("classification").GetString());
                var blockedText = BrowserSyncProviderDiagnosticsFormatter.FormatFromJson(
                    blocked.RootElement.GetRawText());
                AssertTrue(blockedText.StartsWith("Provider diagnostics", StringComparison.Ordinal));
                AssertTrue(blockedText.Contains(
                    "  Classification: clientUpgradeRequired",
                    StringComparison.Ordinal));
                AssertTrue(blockedText.Contains("  Sync allowed: no", StringComparison.Ordinal));
                var blockedUserAction = blocked.RootElement
                    .GetProperty("providerDiagnostics").GetProperty("userAction").GetString()!;
                if (!string.Equals(blockedUserAction, "none", StringComparison.Ordinal))
                {
                    AssertTrue(blockedText.Contains(
                        $"  User action: {blockedUserAction}",
                        StringComparison.Ordinal));
                }
            }

            // Membership-blocked round over the same bumped store: the second
            // device's join is refused and the formatter renders the same
            // blocking diagnosis for the membership envelope.
            var blockedJoinRequestJson = JsonSerializer.Serialize(new Dictionary<string, object>
            {
                ["scope"] = "profile",
                ["actorDeviceId"] = "device-win-2",
                ["memberDeviceId"] = "device-win-2",
                ["displayName"] = "Actrium Windows 2",
                ["platform"] = "Windows",
                ["membershipAction"] = "connect",
                ["generatedAtUnixSeconds"] = 3120,
            });
            using (var blockedJoin = JsonDocument.Parse(await client.RunLocalFolderMembershipRoundAsync(
                cloudRoot,
                blockedJoinRequestJson,
                3120)))
            {
                AssertEqual(
                    "cloudLocalFolderMembership",
                    blockedJoin.RootElement.GetProperty("endpointType").GetString());
                AssertEqual(
                    "clientUpgradeRequired",
                    blockedJoin.RootElement.GetProperty("classification").GetString());
                var joinText = BrowserSyncProviderDiagnosticsFormatter.FormatFromJson(
                    blockedJoin.RootElement.GetRawText());
                AssertTrue(joinText.StartsWith("Provider diagnostics", StringComparison.Ordinal));
                AssertTrue(joinText.Contains(
                    "  Classification: clientUpgradeRequired",
                    StringComparison.Ordinal));
                AssertTrue(joinText.Contains("  Sync allowed: no", StringComparison.Ordinal));
            }

            // Failed provider operations through the real Rust classifier:
            // the error section lists normalized error kinds with the object
            // paths the provider failed on, plus retry/reread intent.
            using var errorClassification = JsonDocument.Parse(
                ActriumCore.BuildBrowserStorageSyncCloudProviderErrorClassificationJson(
                    """
                    {
                        "providerKind": "localFolder",
                        "errors": [
                            {
                                "operationIndex": 0,
                                "operationType": "writeManifest",
                                "path": "Actro/BrowserSync/manifest.json",
                                "providerStatusCode": 412,
                                "message": "etag mismatch"
                            }
                        ]
                    }
                    """,
                    0,
                    3130));
            using var errorDiagnostics = JsonDocument.Parse(
                ActriumCore.BuildBrowserStorageSyncCloudProviderDiagnosticsJson(
                    string.Empty,
                    string.Empty,
                    errorClassification.RootElement.GetRawText(),
                    string.Empty,
                    string.Empty,
                    3130));
            var errorEnvelope = new JsonObject
            {
                ["endpointType"] = "cloudLocalFolderCycle",
                ["classification"] = "cloudStateRereadRequired",
                ["providerErrorClassification"] = JsonNode.Parse(errorClassification.RootElement.GetRawText()),
                ["providerDiagnostics"] = JsonNode.Parse(errorDiagnostics.RootElement.GetRawText()),
            };
            var errorText = BrowserSyncProviderDiagnosticsFormatter.Format(errorEnvelope);
            AssertTrue(errorText.Contains("Provider errors", StringComparison.Ordinal));
            AssertTrue(errorText.Contains(
                "  Classification: cloudStateRereadRequired",
                StringComparison.Ordinal));
            AssertTrue(errorText.Contains("  Failed operations: 1 of 1 (retryable ", StringComparison.Ordinal));
            AssertTrue(errorText.Contains("  Cloud reread planned: yes", StringComparison.Ordinal));
            AssertTrue(errorText.Contains(
                "    - writeManifest Actro/BrowserSync/manifest.json",
                StringComparison.Ordinal));
            AssertTrue(errorText.Contains("      Kind: conflict", StringComparison.Ordinal));
            AssertTrue(errorText.Contains("      Message: etag mismatch", StringComparison.Ordinal));

            // Empty states: no summary yet, malformed summary, and an
            // envelope without diagnostics all render the explicit empty
            // line instead of throwing or emitting blank text.
            AssertEqual(
                BrowserStrings.Get("diagnostics.syncProvider.empty"),
                BrowserSyncProviderDiagnosticsFormatter.FormatFromJson(null));
            AssertEqual(
                BrowserStrings.Get("diagnostics.syncProvider.empty"),
                BrowserSyncProviderDiagnosticsFormatter.FormatFromJson("{ not json"));
            AssertEqual(
                BrowserStrings.Get("diagnostics.syncProvider.empty"),
                BrowserSyncProviderDiagnosticsFormatter.Format(new JsonObject()));
        }
        finally
        {
            DeleteDatabaseFiles(databasePath);
            if (Directory.Exists(cloudRoot))
            {
                Directory.Delete(cloudRoot, recursive: true);
            }
        }
    }),
    ("centralizes browser sync status display strings", () =>
    {
        // Behavior-preserving fold: the status line output for the existing
        // matrix is pinned literally AND against the BrowserStrings entries
        // the policy now reads, so a table edit cannot silently change the
        // status line and a policy edit cannot bypass the table.
        AssertEqual("Syncing browser data...", BrowserSyncStatusPolicy.SyncingStatus);
        AssertEqual("Browser data sync failed", BrowserSyncStatusPolicy.FailedStatus);
        AssertEqual("Browser data sync status unavailable", BrowserSyncStatusPolicy.UnavailableStatus);
        AssertEqual(BrowserStrings.Get("status.sync.syncing"), BrowserSyncStatusPolicy.SyncingStatus);
        AssertEqual(BrowserStrings.Get("status.sync.failed"), BrowserSyncStatusPolicy.FailedStatus);
        AssertEqual(BrowserStrings.Get("status.sync.unavailable"), BrowserSyncStatusPolicy.UnavailableStatus);

        foreach (var (statusJson, expected) in new (string, string)[]
                 {
                     ("""{"status":"idle"}""", "Browser data sync is up to date"),
                     ("""{"status":"pending"}""", "Browser data sync is pending"),
                     ("""{"status":"retryScheduled","nextRunDelaySeconds":7}""",
                         "Browser data sync retry scheduled in 7s"),
                     ("""{"status":"retryScheduled"}""", "Browser data sync retry scheduled"),
                     ("""{"status":"waitingForCredentials","lastClassification":"credentialsUnavailable"}""",
                         "Browser data sync is not configured"),
                     ("""{"status":"waitingForCredentials","lastClassification":"authRequired"}""",
                         "Browser data sync needs sign-in (last result: authRequired)"),
                     ("""{"status":"waitingForCredentials","lastClassification":"serverUnavailable"}""",
                         "Browser data sync needs sign-in (last result: server unavailable)"),
                     ("""{"status":"requiresUserAction","lastClassification":"clientUpgradeRequired"}""",
                         "Browser data sync requires an app update"),
                     ("""{"status":"requiresUserAction","lastClassification":"validationError"}""",
                         "Browser data sync needs attention (last result: validation error)"),
                     ("""{"status":"idle","lastClassification":"credentialsUnavailable"}""",
                         "Browser data sync is up to date (last result: credentials unavailable)"),
                     ("""{"status":"idle","lastClassification":"clientUpgradeRequired"}""",
                         "Browser data sync is up to date (last result: app update required)"),
                     // Success-like classifications never append; unknown
                     // classification tokens append raw so contract growth
                     // stays visible.
                     ("""{"status":"idle","lastClassification":"ok"}""", "Browser data sync is up to date"),
                     ("""{"status":"idle","lastClassification":"success"}""", "Browser data sync is up to date"),
                     ("""{"status":"idle","lastClassification":"mysteryClassification"}""",
                         "Browser data sync is up to date (last result: mysteryClassification)"),
                     ("""{"status":"mysteryStatus"}""", "Browser data sync status unavailable"),
                 })
        {
            AssertEqual(expected, BrowserSyncStatusPolicy.FormatStatusJson(statusJson));
        }

        // The mapped classification wordings live in the string table.
        AssertEqual("credentials unavailable", BrowserStrings.Get("status.sync.result.credentialsUnavailable"));
        AssertEqual("server unavailable", BrowserStrings.Get("status.sync.result.serverUnavailable"));
        AssertEqual("app update required", BrowserStrings.Get("status.sync.result.clientUpgradeRequired"));
        AssertEqual("validation error", BrowserStrings.Get("status.sync.result.validationError"));

        return Task.CompletedTask;
    }),
    ("disconnects browser sync provider and endpoint session", () =>
    {
        var providerPath = CreateTempPath();
        var credentialPath = CreateTempPath();
        try
        {
            var credentialStore = new BrowserStorageSyncCredentialStore(credentialPath);
            credentialStore.SaveSession("prod", "token-win-disconnect");
            var providerStore = new BrowserSyncProviderSettingsStore(providerPath);
            providerStore.Save(providerStore.CreateSnapshot(
                "localFolder", CreateTempDirectoryPath(), "profile"));
            var deviceId = providerStore.Load().DeviceId;
            providerStore.SaveMembershipJoined(2700);

            // Disconnect means "stop browser sync entirely": leftover
            // endpoint credentials must not silently reactivate
            // reference-server sync behind a "not configured" connection row.
            var disconnected = providerStore.DisconnectAndClearEndpointSession(credentialStore);
            AssertEqual(null, disconnected.ProviderKind);
            AssertEqual(null, disconnected.LocalFolderRootPath);
            AssertEqual(null, disconnected.MembershipJoinedAtUnixSeconds);
            AssertEqual(deviceId, disconnected.DeviceId);
            AssertEqual(null, credentialStore.Load());

            // Idempotent with nothing left to clear, and the durable device
            // identity still survives.
            providerStore.DisconnectAndClearEndpointSession(credentialStore);
            AssertEqual(null, credentialStore.Load());
            AssertEqual(deviceId, providerStore.Load().DeviceId);
        }
        finally
        {
            File.Delete(providerPath);
            File.Delete(credentialPath);
        }

        return Task.CompletedTask;
    }),
    ("persists browser storage sync credentials", async () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserStorageSyncCredentialStore(filePath);
        try
        {
            store.Save(store.CreateSnapshot(
                " http://127.0.0.1:8787/ ",
                " token-win-stored ",
                " profile ",
                " beta ",
                12_345));

            var snapshot = store.Load();
            AssertEqual(2, snapshot?.Version);
            AssertEqual("beta", snapshot?.Environment);
            AssertEqual("http://127.0.0.1:8787/", snapshot?.BaseUrl);
            AssertEqual("token-win-stored", snapshot?.AccessToken);
            AssertEqual("profile", snapshot?.Scope);
            AssertEqual(12_345L, snapshot?.SavedAtUnixSeconds);

            // The file on disk must be the self-describing envelope, never a
            // plaintext token: DPAPI on Windows, an explicit plain envelope on
            // non-Windows test hosts only.
            var storedText = File.ReadAllText(filePath);
            using (var storedDocument = JsonDocument.Parse(storedText))
            {
                AssertEqual(
                    OperatingSystem.IsWindows() ? "dpapi" : "plain",
                    storedDocument.RootElement.GetProperty("format").GetString());
                AssertTrue(storedDocument.RootElement.TryGetProperty("payload", out _));
            }

            AssertFalse(storedText.Contains("token-win-stored", StringComparison.Ordinal));

            var credentials = await store.GetCredentialsAsync();
            AssertEqual("http://127.0.0.1:8787/", credentials?.BaseUrl);
            AssertEqual("token-win-stored", credentials?.AccessToken);
            AssertEqual("profile", credentials?.Scope);

            store.SaveSession("prod", " token-win-session ");
            snapshot = store.Load();
            AssertEqual("prod", snapshot?.Environment);
            AssertEqual("https://account.actrium.example", snapshot?.BaseUrl);
            AssertEqual("token-win-session", snapshot?.AccessToken);
            AssertEqual("default", snapshot?.Scope);
            AssertTrue((snapshot?.SavedAtUnixSeconds ?? 0) > 0);

            store.ClearSession("beta");
            AssertTrue(store.Load() is not null);
            store.ClearSession("prod");
            AssertEqual(null, store.Load());

            // A leftover "deviceId" key from an endpoint-era file is tolerated
            // and ignored on read: device identity now lives in the provider
            // settings store, not here, and no migration is required.
            File.WriteAllText(
                filePath,
                """
                {
                    "version": 1,
                    "baseUrl": " http://127.0.0.1:8788/ ",
                    "accessToken": " legacy-token ",
                    "scope": " legacy-scope ",
                    "deviceId": " legacy-device "
                }
                """);
            snapshot = store.Load();
            AssertEqual(2, snapshot?.Version);
            AssertEqual("prod", snapshot?.Environment);
            AssertEqual("http://127.0.0.1:8788/", snapshot?.BaseUrl);
            AssertEqual("legacy-token", snapshot?.AccessToken);
            AssertEqual("legacy-scope", snapshot?.Scope);
            AssertTrue((snapshot?.SavedAtUnixSeconds ?? 0) > 0);

            // Loading a legacy plaintext file migrates it in place: the file
            // is rewritten as an envelope and the token is no longer readable.
            var migratedText = File.ReadAllText(filePath);
            AssertTrue(migratedText.Contains("\"format\"", StringComparison.Ordinal));
            AssertFalse(migratedText.Contains("legacy-token", StringComparison.Ordinal));

            snapshot = store.Load();
            AssertEqual("legacy-token", snapshot?.AccessToken);

            store.Clear();
            AssertEqual(null, store.Load());
            AssertEqual(null, await store.GetCredentialsAsync());
        }
        finally
        {
            File.Delete(filePath);
        }
    }),
    ("fails loudly on corrupt browser sync credential files", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserStorageSyncCredentialStore(filePath);
        try
        {
            // Not JSON at all.
            File.WriteAllText(filePath, "{");
            AssertCredentialLoadFails(store);

            // Envelope with an unknown format.
            File.WriteAllText(filePath, """{"format":"unknown","payload":""}""");
            AssertCredentialLoadFails(store);

            // Envelope whose payload is not base64.
            File.WriteAllText(filePath, """{"format":"dpapi","payload":"%%%"}""");
            AssertCredentialLoadFails(store);

            // DPAPI envelope with an undecryptable payload: on Windows the
            // DPAPI unprotect fails; on non-Windows hosts the format itself
            // is unreadable. Both must throw, never report "signed out".
            File.WriteAllText(
                filePath,
                $$"""{"format":"dpapi","payload":"{{Convert.ToBase64String(new byte[] { 1, 2, 3, 4 })}}"}""");
            AssertCredentialLoadFails(store);
        }
        finally
        {
            File.Delete(filePath);
        }

        return Task.CompletedTask;
    }),
    ("runs browser storage sync coordinator with stored credentials", async () =>
    {
        var databasePath = CreateTempDatabasePath();
        var credentialPath = CreateTempPath();
        var credentialStore = new BrowserStorageSyncCredentialStore(credentialPath);
        try
        {
            credentialStore.Save(credentialStore.CreateSnapshot(
                "http://127.0.0.1:8787/",
                "token-win-stored",
                "profile"));

            var database = new BrowserStorageDatabase(databasePath);
            var cycleResponseJson = ActriumCore.BuildBrowserStorageSyncCycleResponseJson(
                ActriumCore.LoadEmptyBrowserStorageSyncBatchJson("profile", "device-win-stored", 1420),
                """
                {
                    "version": 1,
                    "storageSchemaVersion": 6,
                    "scope": "profile",
                    "deviceId": "device-win-stored",
                    "syncedAtUnixSeconds": 1421,
                    "records": [],
                    "cursors": []
                }
                """);
            var transport = new FakeBrowserStorageSyncTransport(cycleResponseJson);
            var coordinator = new BrowserStorageSyncCoordinator(
                new BrowserStorageSyncClient(database, transport),
                credentialStore);

            using var result = JsonDocument.Parse(await coordinator.RunSyncCycleAsync(1422, 20));

            AssertTrue(result.RootElement.GetProperty("credentialsAvailable").GetBoolean());
            AssertEqual("success", result.RootElement.GetProperty("classification").GetString());
            AssertEqual("Bearer token-win-stored", transport.LastRequest?.Headers["Authorization"]);
            AssertEqual(
                "success",
                result.RootElement.GetProperty("syncResult").GetProperty("classification").GetString());
        }
        finally
        {
            credentialStore.Clear();
            File.Delete(credentialPath);
            DeleteDatabaseFiles(databasePath);
        }
    }),
    ("loads auth endpoint contract from core", () =>
    {
        AssertEqual("prod", ActriumCore.LoadAuthEnvironmentProd());
        AssertEqual("https://account.actrium.example", ActriumCore.LoadAuthAccountBaseUrl("prod"));
        AssertEqual("https://account-actrium.actrium-beta.example", ActriumCore.LoadAuthAccountBaseUrl("beta"));
        AssertEqual("http://account-actrium.actrium-dev.example", ActriumCore.LoadAuthAccountBaseUrl("dev"));
        AssertEqual("https://account.actrium.example", ActriumCore.LoadAuthAccountBaseUrl("unknown"));
        return Task.CompletedTask;
    }),
    ("bounds RN history snapshots and preserves individual and legacy visit identities", () =>
    {
        const string address = "https://example.com/visited";
        var visits = Enumerable.Range(1, 200).Select(index =>
            new BrowserHistoryVisit($"visit-{index}", address, $"Visit {index}", 200 - index));
        var history = visits.Append(new BrowserHistoryVisit(null, "https://example.com/legacy", "Legacy", 0)).ToArray();

        var first = BrowserLibrarySnapshot.History(history, -1);
        AssertEqual(new BrowserLibraryPage(0, 2), first.Page);
        AssertEqual(200, first.Items.Count);
        AssertEqual(200, first.Items.Select(item => item.Id).Distinct().Count());
        AssertEqual("visit-1", first.Items[0].VisitId);
        AssertEqual(199_000L, first.Items[0].VisitTime);
        AssertTrue(!string.IsNullOrWhiteSpace(first.Items[0].VisitDay?.Title));
        AssertTrue(!string.IsNullOrWhiteSpace(first.Items[0].VisitTimeLabel));

        var last = BrowserLibrarySnapshot.History(history, 9);
        AssertEqual(new BrowserLibraryPage(1, 2), last.Page);
        AssertEqual("https://example.com/legacy", last.Items.Single().AppUrl);
        AssertEqual<string?>(null, last.Items.Single().VisitId);
        AssertEqual(new BrowserLibraryPage(0, 1), BrowserLibrarySnapshot.History([], 9).Page);
        return Task.CompletedTask;
    }),
    ("searches all visits before paging and matches only visible titles and addresses", () =>
    {
        var history = Enumerable.Range(1, 201).Select(i =>
            new BrowserHistoryVisit($"v{i}", $"https://user:secret@example.com/{i}", $"\u6587\u6863 {i}", i)).ToArray();
        var result = BrowserLibrarySnapshot.History(history, 1, "\u6863 201");
        AssertEqual(new BrowserLibraryPage(0, 1), result.Page);
        AssertEqual("v201", result.Items.Single().VisitId);
        AssertEqual("v201", BrowserLibrarySnapshot.History(history, 1, "EXAMPLE.com").Items.Single().VisitId);
        AssertEqual(0, BrowserLibrarySnapshot.History(history, 0, "secret").Items.Count);
        return Task.CompletedTask;
    }),
    ("searches bookmarks by title or URL while preserving order and identity", () =>
    {
        BrowserBookmarkItemSnapshot[] bookmarks = [
            new("My Docs", "https://example.com/", 1),
            new("Reference", "https://example.com/docs", 2),
            new("Other", "https://other.example/", 3),
        ];
        var result = BrowserLibrarySnapshot.Bookmarks(bookmarks, "DOCS");
        AssertEqual(2, result.Items.Count);
        AssertEqual(bookmarks[1].Address, result.Items[0].Id);
        AssertEqual(bookmarks[0].Address, result.Items[1].Id);
        AssertEqual(3, BrowserLibrarySnapshot.Bookmarks(bookmarks, "").Items.Count);
        return Task.CompletedTask;
    }),
    ("builds RN bookmark snapshots with stable identities and newest first", () =>
    {
        var older = new BrowserBookmarkItemSnapshot("Older", "https://example.com/older", 1);
        var newer = new BrowserBookmarkItemSnapshot("Newer", "https://example.com/newer", 2);
        var snapshot = BrowserLibrarySnapshot.Bookmarks([older, newer]);

        AssertEqual<BrowserLibraryPage?>(null, snapshot.Page);
        AssertEqual(newer.Address, snapshot.Items[0].Id);
        AssertEqual(2_000L, snapshot.Items[0].CreatedAt);
        var json = JsonSerializer.Serialize(snapshot, new JsonSerializerOptions(JsonSerializerDefaults.Web));
        AssertTrue(json.Contains("\"appURL\"", StringComparison.Ordinal));
        AssertFalse(json.Contains("visitTime", StringComparison.Ordinal));
        AssertFalse(json.Contains("visitId", StringComparison.Ordinal));
        return Task.CompletedTask;
    }),
    ("sends safe history addresses and native date labels to RN", () =>
    {
        var today = DateTimeOffset.Now;
        var snapshot = BrowserLibrarySnapshot.History([
            new BrowserHistoryVisit("visit-1", "https://user:secret@example.com/?q=<x>", "Example <Docs>", today.ToUnixTimeSeconds()),
            new BrowserHistoryVisit("visit-2", "https://example.com/older", "Older visit", today.AddDays(-1).ToUnixTimeSeconds()),
            new BrowserHistoryVisit("visit-3", "about:history", "System page", today.ToUnixTimeSeconds()),
        ], 0);

        AssertEqual(2, snapshot.Items.Count);
        AssertEqual("Example <Docs>", snapshot.Items[0].Title);
        AssertEqual(new Uri("https://example.com/?q=<x>").AbsoluteUri, snapshot.Items[0].AppUrl);
        AssertTrue(snapshot.Items[0].VisitDay!.Title.StartsWith("Today", StringComparison.Ordinal));
        AssertTrue(snapshot.Items[1].VisitDay!.Title.StartsWith("Yesterday", StringComparison.Ordinal));
        AssertEqual(today.ToLocalTime().ToString("t"), snapshot.Items[0].VisitTimeLabel);
        return Task.CompletedTask;
    }),
    ("round trips browser window state snapshots", () =>
    {
        var filePath = CreateTempPath();
        var store = new BrowserWindowStateStore(filePath);
        var snapshot = store.CreateSnapshot(120, 80, 1440, 900, isMaximized: true);

        store.Save(snapshot);
        var restored = store.Load();

        AssertEqual(1, restored?.Version);
        AssertEqual(120, restored?.X);
        AssertEqual(80, restored?.Y);
        AssertEqual(1440, restored?.Width);
        AssertEqual(900, restored?.Height);
        AssertEqual(true, restored?.IsMaximized);
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("normalizes browser window state size", () =>
    {
        var store = new BrowserWindowStateStore(CreateTempPath());
        var snapshot = store.CreateSnapshot(12, 34, 10, 20, isMaximized: false);

        AssertEqual(12, snapshot.X);
        AssertEqual(34, snapshot.Y);
        AssertEqual(BrowserWindowStateStore.MinimumWidth, snapshot.Width);
        AssertEqual(BrowserWindowStateStore.MinimumHeight, snapshot.Height);
        AssertFalse(snapshot.IsMaximized);
        return Task.CompletedTask;
    }),
    ("ignores corrupt browser window state files", () =>
    {
        var filePath = CreateTempPath();
        File.WriteAllText(filePath, "{not-json");
        var store = new BrowserWindowStateStore(filePath);

        AssertEqual(null, store.Load());
        File.Delete(filePath);
        return Task.CompletedTask;
    }),
    ("reopens closed tabs in last-closed order", () =>
    {
        var stack = new BrowserClosedTabStack();

        stack.Push(new BrowserSessionTabSnapshot("One", "https://example.com/one"));
        stack.Push(new BrowserSessionTabSnapshot("Two", "example.com/two"));

        AssertTrue(stack.CanReopen);
        AssertEqual(2, stack.Count);

        var second = stack.Pop();
        AssertEqual("Two", second?.Title);
        AssertEqual("https://example.com/two", second?.Address);

        var first = stack.Pop();
        AssertEqual("One", first?.Title);
        AssertEqual("https://example.com/one", first?.Address);
        AssertFalse(stack.CanReopen);
        return Task.CompletedTask;
    }),
    ("ignores invalid closed tab snapshots", () =>
    {
        var stack = new BrowserClosedTabStack();

        stack.Push(new BrowserSessionTabSnapshot("Bad", "javascript:alert(1)"));

        AssertFalse(stack.CanReopen);
        AssertEqual(0, stack.Count);
        AssertEqual(null, stack.Pop());
        return Task.CompletedTask;
    }),
    ("returns core status over host bridge", async () =>
    {
        var dispatcher = CreateDispatcher(Guid.NewGuid());
        using var response = await DispatchAsync(dispatcher, "core", HostBridgeDispatcher.GetCoreStatusMethod);

        AssertOkResponse(response, "core");
        var result = response.RootElement.GetProperty("result");
        AssertEqual("Actrium", result.GetProperty("productName").GetString());
        AssertEqual((uint)1, result.GetProperty("cApiVersion").GetUInt32());
        AssertEqual("ask", result.GetProperty("supportedContractName").GetString());
    }),
    ("dispatches open tab params with owner tab id", async () =>
    {
        var ownerTabId = Guid.NewGuid();
        Guid? receivedOwnerTabId = null;
        HostOpenTabRequest? receivedRequest = null;
        var dispatcher = CreateDispatcher(
            ownerTabId,
            openTabAsync: (sourceTabId, request) =>
            {
                receivedOwnerTabId = sourceTabId;
                receivedRequest = request;
                var tab = new HostTabPayload("new-tab", request.Title ?? "New Tab", request.Url ?? "", true, false, false, false);
                return Task.FromResult(new HostOpenTabPayload(tab.TabId, tab));
            });

        using var response = await DispatchAsync(
            dispatcher,
            "open",
            HostBridgeDispatcher.OpenTabMethod,
            new { url = "https://example.com", title = "Docs", activate = false });

        AssertOkResponse(response, "open");
        AssertEqual(ownerTabId, receivedOwnerTabId);
        AssertEqual("https://example.com", receivedRequest?.Url);
        AssertEqual("Docs", receivedRequest?.Title);
        AssertEqual(false, receivedRequest?.Activate);
        AssertEqual("new-tab", response.RootElement.GetProperty("result").GetProperty("tabId").GetString());
    }),
    ("rejects host bridge calls from remote documents", async () =>
    {
        var dispatcher = CreateDispatcher(Guid.NewGuid());
        using var response = await DispatchAsync(
            dispatcher,
            "blocked",
            HostBridgeDispatcher.GetTabsMethod,
            source: "https://example.com/app");

        AssertErrorResponse(response, "blocked", "forbidden_source");
    }),
    ("keeps request id when params are invalid", async () =>
    {
        var dispatcher = CreateDispatcher(Guid.NewGuid());
        using var response = await DispatchRawAsync(
            dispatcher,
            """
            {
              "type": "actro.host.request",
              "id": "bad-params",
              "method": "actro.host.navigate",
              "params": "not-an-object"
            }
            """);

        AssertErrorResponse(response, "bad-params", "invalid_json");
    }),
    ("resolves browser theme from system app mode", () =>
    {
        AssertTrue(ReferenceEquals(BrowserTheme.Dark, BrowserThemeSelectionPolicy.Resolve(0)));
        AssertTrue(ReferenceEquals(BrowserTheme.Light, BrowserThemeSelectionPolicy.Resolve(1)));
        AssertTrue(ReferenceEquals(BrowserTheme.Light, BrowserThemeSelectionPolicy.Resolve(null)));
        AssertTrue(ReferenceEquals(BrowserTheme.Light, BrowserThemeSelectionPolicy.Resolve(2)));
        AssertTrue(ReferenceEquals(BrowserTheme.Light, BrowserThemeSelectionPolicy.Resolve(-1)));
        AssertFalse(BrowserTheme.Light.IsDark);
        AssertTrue(BrowserTheme.Dark.IsDark);
        return Task.CompletedTask;
    }),
    ("keeps browser theme palettes complete and distinct", () =>
    {
        var lightColors = BrowserTheme.Light.Colors;
        var darkColors = BrowserTheme.Dark.Colors;
        AssertEqual(17, lightColors.Count);
        AssertEqual(lightColors.Count, darkColors.Count);
        foreach (var (role, lightColor) in lightColors)
        {
            AssertTrue(darkColors.ContainsKey(role));
            AssertEqual(255, (int)lightColor.A);
            AssertEqual(255, (int)darkColors[role].A);
            if (role == nameof(BrowserTheme.Accent))
            {
                // The accent is deliberately shared between both palettes and
                // the internal document stylesheet.
                AssertEqual(lightColor, darkColors[role]);
            }
            else
            {
                AssertFalse(lightColor == darkColors[role]);
            }
        }

        AssertEqual("Segoe UI", BrowserTheme.UiFontFamily);
        AssertEqual(10f, BrowserTheme.UiFontPointSize);
        AssertTrue(BrowserTheme.MonoFontFamilies.Count > 0);
        AssertTrue(BrowserTheme.GlyphFontFamilies.Count > 0);
        return Task.CompletedTask;
    }),
    ("scales browser theme metrics per dpi", () =>
    {
        AssertEqual(44, BrowserTheme.Metrics.ToolbarHeight);
        AssertEqual(40, BrowserTheme.Metrics.FindBarHeight);
        AssertEqual(32, BrowserTheme.Metrics.TabRowHeight);

        AssertEqual(44, BrowserTheme.Metrics.Scale(44, 96));
        AssertEqual(55, BrowserTheme.Metrics.Scale(44, 120));
        AssertEqual(66, BrowserTheme.Metrics.Scale(44, 144));
        AssertEqual(88, BrowserTheme.Metrics.Scale(44, 192));
        AssertEqual(50, BrowserTheme.Metrics.Scale(40, 120));
        // Half values round away from zero: 3 * 120 / 96 = 3.75, 1 * 144 / 96 = 1.5.
        AssertEqual(4, BrowserTheme.Metrics.Scale(3, 120));
        AssertEqual(2, BrowserTheme.Metrics.Scale(1, 144));
        AssertEqual(0, BrowserTheme.Metrics.Scale(0, 192));
        return Task.CompletedTask;
    }),
    ("maps toolbar commands to Segoe MDL2 Assets glyphs", () =>
    {
        // Codepoint-to-name pairs verified against the Segoe MDL2 Assets
        // reference. The app targets Win10 19041, where Segoe Fluent Icons
        // is not installed, so a Fluent-only codepoint would render as tofu
        // under the MDL2 fallback. Extend this whitelist only with
        // codepoints confirmed to exist in Segoe MDL2 Assets.
        var mdl2Whitelist = new Dictionary<char, string>
        {
            ['\uE710'] = "Add",
            ['\uE711'] = "Cancel",
            ['\uE712'] = "More",
            ['\uE72A'] = "Forward",
            ['\uE72B'] = "Back",
            ['\uE72C'] = "Refresh",
            ['\uE734'] = "FavoriteStar",
            ['\uE735'] = "FavoriteStarFill",
            ['\uE89F'] = "ClosePane",
            ['\uE8A0'] = "OpenPane",
            ['\uE8A9'] = "ViewAll",
        };

        AssertTrue(BrowserGlyphs.All.Count > 0);
        foreach (var glyph in BrowserGlyphs.All)
        {
            // Icon-font glyphs live in the Private Use Area, never among
            // printable characters.
            AssertTrue(glyph >= '\uE700' && glyph <= '\uF8FF');
            AssertTrue(mdl2Whitelist.ContainsKey(glyph));
        }

        AssertEqual(BrowserGlyphs.All.Count, BrowserGlyphs.All.Distinct().Count());

        // Exactly the toolbar-invocable commands are mapped; the flip states
        // (stop, filled star) and the non-command glyph (the app menu
        // ellipsis) stay inside All so nothing bypasses the whitelist above.
        var expectedCommands = new[]
        {
            BrowserMenuCommand.NewTab,
            BrowserMenuCommand.ToggleTabOverview,
            BrowserMenuCommand.Back,
            BrowserMenuCommand.Forward,
            BrowserMenuCommand.Reload,
            BrowserMenuCommand.Stop,
            BrowserMenuCommand.BookmarkPage,
        };
        AssertEqual(expectedCommands.Length, BrowserGlyphs.CommandGlyphs.Count);
        foreach (var command in expectedCommands)
        {
            AssertTrue(BrowserGlyphs.CommandGlyphs.ContainsKey(command));
            AssertEqual(BrowserGlyphs.CommandGlyphs[command], BrowserGlyphs.Get(command));
            AssertTrue(BrowserGlyphs.All.Contains(BrowserGlyphs.Get(command)));
        }

        // The state flips must be visibly distinct pairs.
        AssertTrue(BrowserGlyphs.Get(BrowserMenuCommand.Reload) != BrowserGlyphs.Get(BrowserMenuCommand.Stop));
        AssertTrue(BrowserGlyphs.BookmarkStar != BrowserGlyphs.BookmarkStarFilled);

        // An unmapped command is a wiring bug and must throw loudly.
        var unmappedCommandThrew = false;
        try
        {
            _ = BrowserGlyphs.Get(BrowserMenuCommand.Exit);
        }
        catch (ArgumentOutOfRangeException)
        {
            unmappedCommandThrew = true;
        }

        AssertTrue(unmappedCommandThrew);
        return Task.CompletedTask;
    }),
    ("builds shared document stylesheet with both palettes", () =>
    {
        var css = BrowserDocumentStylePolicy.RootCss;
        AssertTrue(css.Contains(":root {", StringComparison.Ordinal));
        AssertTrue(css.Contains("@media (prefers-color-scheme: dark)", StringComparison.Ordinal));
        AssertTrue(css.Contains("#165dff", StringComparison.Ordinal));
        AssertEqual("#eceef2", BrowserDocumentStylePolicy.FormatColor(BrowserTheme.Light.WindowBackground));
        AssertTrue(css.Contains(
            BrowserDocumentStylePolicy.FormatColor(BrowserTheme.Light.WindowBackground),
            StringComparison.Ordinal));
        AssertTrue(css.Contains(
            BrowserDocumentStylePolicy.FormatColor(BrowserTheme.Dark.WindowBackground),
            StringComparison.Ordinal));
        AssertTrue(css.Contains("color-scheme: light", StringComparison.Ordinal));
        AssertTrue(css.Contains("color-scheme: dark", StringComparison.Ordinal));
        return Task.CompletedTask;
    }),
    ("embeds shared stylesheet exactly once in the navigation error document", () =>
    {
        var css = BrowserDocumentStylePolicy.RootCss;
        var errorDocument = BrowserNavigationErrorPolicy.BuildErrorDocument(
            "https://example.com/",
            "Timeout");
        AssertEqual(1, CountOccurrences(errorDocument, css));
        AssertTrue(errorDocument.Contains("var(--page-background)", StringComparison.Ordinal));

        return Task.CompletedTask;
    }),
    ("centralizes user-visible chrome strings under well-formed keys", () =>
    {
        AssertTrue(BrowserStrings.All.Count > 0);
        foreach (var (key, value) in BrowserStrings.All)
        {
            AssertFalse(string.IsNullOrWhiteSpace(value));
            AssertTrue(key.Contains('.', StringComparison.Ordinal));
            AssertFalse(key.StartsWith('.'));
            AssertFalse(key.EndsWith('.'));
            AssertTrue(key.All(character => char.IsAsciiLetterOrDigit(character) || character == '.'));
        }

        AssertEqual("Actrium", BrowserStrings.Get("window.title.product"));
        AssertEqual("Actrium Private", BrowserStrings.Get("window.title.privateProduct"));
        AssertEqual("New Tab", BrowserStrings.Get("tab.defaultTitle"));
        AssertEqual("Browser Data Sync", BrowserStrings.Get("dialog.syncSettings.title"));
        // The endpoint-token dialog is demoted to the development-only
        // reference path and its title says so.
        AssertEqual(
            "Reference Server Connection (Development)",
            BrowserStrings.Get("dialog.sync.title"));
        return Task.CompletedTask;
    }),
    ("falls back to the key itself for unknown chrome strings", () =>
    {
        AssertFalse(BrowserStrings.All.ContainsKey("status.doesNotExist"));
        AssertEqual("status.doesNotExist", BrowserStrings.Get("status.doesNotExist"));
        AssertEqual("status.doesNotExist", BrowserStrings.Format("status.doesNotExist"));
        return Task.CompletedTask;
    }),
    ("formats parameterized chrome strings with declared placeholder arity", () =>
    {
        foreach (var (key, value) in BrowserStrings.All)
        {
            var indices = CollectFormatPlaceholderIndices(value);
            var arity = indices.Count == 0 ? 0 : indices.Max() + 1;
            // Contiguous from {0}: a skipped slot would mean an argument list
            // that can never satisfy every placeholder.
            for (var slot = 0; slot < arity; slot++)
            {
                AssertTrue(indices.Contains(slot));
            }

            var args = Enumerable.Range(0, arity)
                .Select(slot => (object)$"[arg{slot}]")
                .ToArray();
            var formatted = BrowserStrings.Format(key, args);
            for (var slot = 0; slot < arity; slot++)
            {
                AssertTrue(formatted.Contains($"[arg{slot}]", StringComparison.Ordinal));
            }
        }

        AssertEqual(
            "Search engine: DuckDuckGo",
            BrowserStrings.Format("status.searchEngineChanged", "DuckDuckGo"));
        AssertEqual("Zoom 125%", BrowserStrings.Format("status.zoomLevel", "125%"));
        AssertEqual(
            "Page - Actrium",
            BrowserStrings.Format("window.title.documentFormat", "Page", "Actrium"));
        return Task.CompletedTask;
    }),
    ("exposes every menu command in the compact menu model exactly once", () =>
    {
        var commandItems = BrowserMenuModel.Flatten(BrowserMenuModel.BuildItems())
            .Where(item => item.Command is not null)
            .ToList();
        var engines = BrowserSearchEnginePolicy.Engines;

        foreach (var command in Enum.GetValues<BrowserMenuCommand>())
        {
            var matches = commandItems.Where(item => item.Command == command).ToList();
            if (command == BrowserMenuCommand.SelectSearchEngine)
            {
                // One checkable item per Rust-core engine, addressed through
                // the argument channel with pairwise-distinct engine ids.
                AssertEqual(engines.Count, matches.Count);
                var arguments = matches.Select(item => item.Argument).ToList();
                AssertEqual(engines.Count, arguments.Distinct(StringComparer.Ordinal).Count());
                foreach (var engine in engines)
                {
                    AssertTrue(arguments.Contains(engine.Id));
                    AssertTrue(matches.All(item => item.IsCheckable));
                }
            }
            else
            {
                AssertEqual(1, matches.Count);
                AssertTrue(matches[0].Argument is null);
            }
        }

        return Task.CompletedTask;
    }),
    ("keeps compact menu shortcuts unique and aliases valid", () =>
    {
        var items = BrowserMenuModel.Flatten(BrowserMenuModel.BuildItems()).ToList();
        var primaries = items
            .Where(item => item.Shortcut is not null)
            .Select(item => item.Shortcut!)
            .ToList();
        AssertEqual(primaries.Count, primaries.Distinct().Count());

        var aliasShortcuts = BrowserMenuModel.Aliases.Select(alias => alias.Shortcut).ToList();
        AssertEqual(aliasShortcuts.Count, aliasShortcuts.Distinct().Count());
        foreach (var alias in BrowserMenuModel.Aliases)
        {
            // Aliases add key variants, they never shadow a primary chord,
            // and each one targets a command that exists in the menu.
            AssertFalse(primaries.Contains(alias.Shortcut));
            AssertTrue(items.Any(item => item.Command == alias.Command));
        }

        var openers = BrowserMenuModel.MenuOpenShortcuts;
        AssertEqual(3, openers.Count);
        AssertEqual(openers.Count, openers.Distinct().Count());
        foreach (var opener in openers)
        {
            AssertFalse(primaries.Contains(opener));
            AssertFalse(aliasShortcuts.Contains(opener));
        }

        foreach (var shortcut in primaries.Concat(aliasShortcuts).Concat(openers))
        {
            AssertFalse(string.IsNullOrWhiteSpace(shortcut.Key));
        }

        return Task.CompletedTask;
    }),
    ("preserves the legacy keyboard shortcut table across primaries and aliases", () =>
    {
        var expected = new Dictionary<(bool Control, bool Shift, bool Alt, string Key), BrowserMenuCommand>
        {
            [(true, false, false, "T")] = BrowserMenuCommand.NewTab,
            [(true, false, false, "N")] = BrowserMenuCommand.NewWindow,
            [(true, true, false, "N")] = BrowserMenuCommand.NewPrivateWindow,
            [(true, false, false, "W")] = BrowserMenuCommand.CloseTab,
            [(true, true, false, "T")] = BrowserMenuCommand.ReopenClosedTab,
            [(true, false, false, "L")] = BrowserMenuCommand.FocusAddress,
            [(true, false, false, "F")] = BrowserMenuCommand.Find,
            [(true, false, false, "H")] = BrowserMenuCommand.ShowHistory,
            [(true, false, false, "D")] = BrowserMenuCommand.BookmarkPage,
            [(true, false, false, "J")] = BrowserMenuCommand.OpenDownloadsFolder,
            [(true, false, false, "R")] = BrowserMenuCommand.Reload,
            [(true, false, false, "P")] = BrowserMenuCommand.Print,
            [(true, false, false, "S")] = BrowserMenuCommand.SavePdf,
            [(true, false, false, "O")] = BrowserMenuCommand.OpenFile,
            [(true, true, false, "O")] = BrowserMenuCommand.ShowBookmarks,
            [(true, true, false, "I")] = BrowserMenuCommand.DevTools,
            [(true, true, false, "Delete")] = BrowserMenuCommand.ClearBrowsingData,
            [(true, false, false, "Oemplus")] = BrowserMenuCommand.ZoomIn,
            [(true, true, false, "Oemplus")] = BrowserMenuCommand.ZoomIn,
            [(true, false, false, "Add")] = BrowserMenuCommand.ZoomIn,
            [(true, false, false, "OemMinus")] = BrowserMenuCommand.ZoomOut,
            [(true, false, false, "Subtract")] = BrowserMenuCommand.ZoomOut,
            [(true, false, false, "D0")] = BrowserMenuCommand.ZoomReset,
            [(true, false, false, "NumPad0")] = BrowserMenuCommand.ZoomReset,
            [(false, false, false, "F11")] = BrowserMenuCommand.FullScreen,
            // Added with the vertical sidebar slice: Edge vertical-tabs chord.
            // Added with the tab-overview slice: overview toggle chord.
            [(true, true, false, "A")] = BrowserMenuCommand.ToggleTabOverview,
            [(false, false, false, "F5")] = BrowserMenuCommand.Reload,
            [(false, false, false, "F3")] = BrowserMenuCommand.FindNext,
            [(false, true, false, "F3")] = BrowserMenuCommand.FindPrevious,
            [(false, false, true, "Left")] = BrowserMenuCommand.Back,
            [(false, false, true, "Right")] = BrowserMenuCommand.Forward,
            [(false, false, true, "Home")] = BrowserMenuCommand.Home,
            [(false, false, true, "F4")] = BrowserMenuCommand.Exit,
        };

        var actual = new Dictionary<(bool, bool, bool, string), BrowserMenuCommand>();
        foreach (var item in BrowserMenuModel.Flatten(BrowserMenuModel.BuildItems()))
        {
            if (item.Shortcut is BrowserShortcut shortcut && item.Command is BrowserMenuCommand command)
            {
                actual[(shortcut.Control, shortcut.Shift, shortcut.Alt, shortcut.Key)] = command;
            }
        }

        foreach (var alias in BrowserMenuModel.Aliases)
        {
            var shortcut = alias.Shortcut;
            actual[(shortcut.Control, shortcut.Shift, shortcut.Alt, shortcut.Key)] = alias.Command;
        }

        AssertEqual(expected.Count, actual.Count);
        foreach (var (chord, command) in expected)
        {
            AssertTrue(actual.TryGetValue(chord, out var actualCommand));
            AssertEqual(command, actualCommand);
        }

        // Tab switching stays in MainForm.TryHandleTabShortcut: the model
        // must never claim the reserved Ctrl tab-cycling and tab-index keys.
        var reservedKeys = new[]
        {
            "Tab", "PageDown", "PageUp",
            "D1", "D2", "D3", "D4", "D5", "D6", "D7", "D8", "D9",
            "NumPad1", "NumPad2", "NumPad3", "NumPad4", "NumPad5",
            "NumPad6", "NumPad7", "NumPad8", "NumPad9",
        };
        foreach (var (chord, _) in actual)
        {
            AssertFalse(chord.Item1 && reservedKeys.Contains(chord.Item4));
        }

        return Task.CompletedTask;
    }),
    ("resolves every compact menu string key", () =>
    {
        foreach (var item in BrowserMenuModel.Flatten(BrowserMenuModel.BuildItems()))
        {
            if (item.IsSeparator)
            {
                AssertTrue(item.Command is null);
                AssertTrue(item.StringKey is null);
                continue;
            }

            if (item.StringKey is string stringKey)
            {
                AssertTrue(BrowserStrings.All.ContainsKey(stringKey));
                AssertTrue(stringKey.StartsWith("menu.", StringComparison.Ordinal));
            }
            else
            {
                // Only runtime-labelled items (search engines) may skip the
                // string table, and they must carry a display name.
                AssertEqual(BrowserMenuCommand.SelectSearchEngine, item.Command);
                AssertFalse(string.IsNullOrWhiteSpace(item.LiteralText));
            }

            // Submenu headers group commands, they do not execute one.
            if (item.Children.Count > 0)
            {
                AssertTrue(item.Command is null);
                AssertTrue(item.Shortcut is null);
            }
        }

        return Task.CompletedTask;
    }),
    ("resolves escape precedence in order", () =>
    {
        // Full truth table: overview > find bar > full screen (page or
        // browser) > stop. The overview overlay is the topmost surface, so
        // its dismissal outranks everything below it.
        AssertEqual(BrowserEscapeAction.None, BrowserEscapePolicy.Resolve(false, false, false, false, false));
        AssertEqual(BrowserEscapeAction.Stop, BrowserEscapePolicy.Resolve(false, false, false, false, true));
        AssertEqual(BrowserEscapeAction.ExitFullScreen, BrowserEscapePolicy.Resolve(false, false, false, true, false));
        AssertEqual(BrowserEscapeAction.ExitFullScreen, BrowserEscapePolicy.Resolve(false, false, false, true, true));
        AssertEqual(BrowserEscapeAction.ExitFullScreen, BrowserEscapePolicy.Resolve(false, false, true, false, false));
        AssertEqual(BrowserEscapeAction.ExitFullScreen, BrowserEscapePolicy.Resolve(false, false, true, false, true));
        AssertEqual(BrowserEscapeAction.ExitFullScreen, BrowserEscapePolicy.Resolve(false, false, true, true, false));
        AssertEqual(BrowserEscapeAction.ExitFullScreen, BrowserEscapePolicy.Resolve(false, false, true, true, true));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, false, false, false));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, false, false, true));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, false, true, false));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, false, true, true));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, true, false, false));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, true, false, true));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, true, true, false));
        AssertEqual(BrowserEscapeAction.CloseFindBar, BrowserEscapePolicy.Resolve(false, true, true, true, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, false, false, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, false, false, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, false, true, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, false, true, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, true, false, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, true, false, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, true, true, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, false, true, true, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, false, false, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, false, false, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, false, true, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, false, true, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, true, false, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, true, false, true));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, true, true, false));
        AssertEqual(BrowserEscapeAction.DismissOverview, BrowserEscapePolicy.Resolve(true, true, true, true, true));
        return Task.CompletedTask;
    }),
    ("computes overview card grid columns and rectangles", () =>
    {
        // Column count adapts to viewport width: 1280px fits 4 columns, 600px fits 2, 400px fits 1.
        AssertEqual(4, BrowserTabOverviewPolicy.Columns(1280, 800, 4, 96));
        var five = BrowserTabOverviewPolicy.CardRects(1280, 800, 5, 96);
        AssertEqual(5, five.Count);
        AssertEqual(five[0].Y, five[1].Y);          // first row shares a top edge
        AssertTrue(five[0].X < five[1].X);          // second card sits to the right
        AssertEqual(five[0].X, five[4].X);          // fifth card wraps to the left column of row 2
        AssertTrue(five[4].Y > five[0].Y);          // second row sits lower
        AssertEqual(4, BrowserTabOverviewPolicy.Columns(1280, 800, 2, 96));
        AssertEqual(2, BrowserTabOverviewPolicy.Columns(600, 800, 4, 96));
        var twoCol = BrowserTabOverviewPolicy.CardRects(600, 800, 4, 96);
        AssertEqual(twoCol[0].X, twoCol[2].X);      // third card wraps to left column in 2-col layout
        AssertTrue(twoCol[2].Y > twoCol[0].Y);
        AssertEqual(1, BrowserTabOverviewPolicy.Columns(400, 800, 4, 96));

        // Over four cells the grid opens up columns; every cell is placed.
        AssertTrue(BrowserTabOverviewPolicy.Columns(1280, 800, 8, 96) >= 1);
        AssertEqual(8, BrowserTabOverviewPolicy.CardRects(1280, 800, 8, 96).Count);

        // A card keeps the browsing viewport aspect ratio (within rounding).
        var rect = BrowserTabOverviewPolicy.CardRects(1280, 800, 8, 96)[0];
        AssertTrue(rect.Width >= 1 && rect.Height >= 1);
        AssertTrue(Math.Abs(((double)rect.Width / rect.Height) - (1280.0 / 800.0)) < 0.05);

        // Degenerate widths still produce drawable 1px cards; empty cells empty.
        var degenerate = BrowserTabOverviewPolicy.CardRects(0, 800, 3, 96);
        AssertEqual(3, degenerate.Count);
        foreach (var cardRect in degenerate)
        {
            AssertTrue(cardRect.Width >= 1);
            AssertTrue(cardRect.Height >= 1);
        }

        AssertEqual(0, BrowserTabOverviewPolicy.Columns(1280, 800, 0, 96));
        AssertEqual(0, BrowserTabOverviewPolicy.CardRects(1280, 800, 0, 96).Count);
        AssertEqual(0, BrowserTabOverviewPolicy.ContentHeight(1280, 800, 0, 96));
        return Task.CompletedTask;
    }),
    ("keeps every overview card inside the viewport", () =>
    {
        // The column search must account for the minimum card width: with
        // many tabs at a compact viewport the fitted width fell below it, and
        // widening the cards without dropping columns pushed the last cards
        // and the "+" tile past the right edge (the panel only scrolls
        // vertically). 944 x 526 with 39 tabs plus "+" used to pick eight
        // columns starting at x = 1064 in a 944px viewport.
        foreach (var (width, height, cells, dpi) in new[]
        {
            (944, 526, 40, 96),
            (944, 526, 7, 96),
            (640, 480, 40, 96),
            (1280, 800, 40, 96),
            (3840, 2000, 40, 96),
            (2560, 1440, 40, 192),
        })
        {
            var rects = BrowserTabOverviewPolicy.CardRects(width, height, cells, dpi);
            AssertEqual(cells, rects.Count);
            foreach (var rect in rects)
            {
                AssertTrue(rect.Left >= 0);
                AssertTrue(rect.Right <= width);
            }
        }
        return Task.CompletedTask;
    }),
    ("scales overview card grid metrics with DPI", () =>
    {
        AssertEqual(48, BrowserTabOverviewPolicy.TitleBarHeight(192));
        AssertEqual(8, BrowserTabOverviewPolicy.TitleBarGap(192));
        AssertEqual(240, BrowserTabOverviewPolicy.MinCardWidth(192));
        AssertEqual(90, BrowserTabOverviewPolicy.ThumbnailHeight(160));

        AssertEqual(8, BrowserTabOverviewPolicy.CardRects(2560, 1440, 8, 192).Count);
        AssertTrue(BrowserTabOverviewPolicy.ContentHeight(2560, 1440, 8, 192) > 0);
        AssertTrue(BrowserTabOverviewPolicy.ContentHeight(1280, 800, 4, 96) > 0);
        return Task.CompletedTask;
    }),
};

foreach (var test in tests)
{
    await test.Run();
    Console.WriteLine($"[ok] {test.Name}");
}

static HostBridgeDispatcher CreateDispatcher(
    Guid ownerTabId,
    Func<Guid, HostOpenTabRequest, Task<HostOpenTabPayload>>? openTabAsync = null)
{
    return new HostBridgeDispatcher(
        ownerTabId,
        new HostBridgeActions(
            () => ActriumCoreStatus.Available("Actrium", 1, "ask", 1, 2, 3),
            openTabAsync ?? ((_, request) =>
            {
                var tab = new HostTabPayload("new-tab", request.Title ?? "New Tab", request.Url ?? "", true, false, false, false);
                return Task.FromResult(new HostOpenTabPayload(tab.TabId, tab));
            }),
            (_, _) => Task.FromResult(true),
            _ => Task.FromResult(true),
            (_, request) =>
            {
                var tab = new HostTabPayload("active", "Active", request.Url ?? request.Address ?? "", true, false, false, false);
                return Task.FromResult(tab);
            },
            () => new HostTabsPayload("active", [new HostTabPayload("active", "Active", NavigationPolicy.HomeAddress, true, false, false, false)]),
            () => new HostTabPayload("active", "Active", NavigationPolicy.HomeAddress, true, false, false, false)));
}

static Task<JsonDocument> DispatchAsync(
    HostBridgeDispatcher dispatcher,
    string id,
    string method,
    object? parameters = null,
    string source = "")
{
    var request = JsonSerializer.Serialize(new
    {
        type = HostBridgeDispatcher.RequestType,
        id,
        method,
        @params = parameters,
    });

    return DispatchRawAsync(dispatcher, request, source);
}

static async Task<JsonDocument> DispatchRawAsync(HostBridgeDispatcher dispatcher, string request, string source = "")
{
    var response = await dispatcher.HandleMessageJsonAsync(request, source);
    return JsonDocument.Parse(response);
}

static void AssertOkResponse(JsonDocument response, string id)
{
    var root = response.RootElement;
    AssertEqual(HostBridgeDispatcher.ResponseType, root.GetProperty("type").GetString());
    AssertEqual(id, root.GetProperty("id").GetString());
    AssertTrue(root.GetProperty("ok").GetBoolean());
}

static void AssertErrorResponse(JsonDocument response, string id, string code)
{
    var root = response.RootElement;
    AssertEqual(HostBridgeDispatcher.ResponseType, root.GetProperty("type").GetString());
    AssertEqual(id, root.GetProperty("id").GetString());
    AssertFalse(root.GetProperty("ok").GetBoolean());
    AssertEqual(code, root.GetProperty("error").GetProperty("code").GetString());
}

static int CountOccurrences(string text, string value)
{
    var count = 0;
    var index = 0;
    while ((index = text.IndexOf(value, index, StringComparison.Ordinal)) >= 0)
    {
        count += 1;
        index += value.Length;
    }

    return count;
}

// Collects the {n} composite-format placeholder indices of a string table
// value. The table only uses plain positional placeholders, so anything
// between braces that is not a decimal index (or an escaped brace) is a
// malformed entry and fails the test via the thrown parse exception.
static List<int> CollectFormatPlaceholderIndices(string format)
{
    var indices = new List<int>();
    for (var position = 0; position < format.Length; position++)
    {
        if (format[position] != '{')
        {
            continue;
        }

        if (position + 1 < format.Length && format[position + 1] == '{')
        {
            position += 1;
            continue;
        }

        var closing = format.IndexOf('}', position + 1);
        AssertTrue(closing > position);
        indices.Add(int.Parse(format[(position + 1)..closing], System.Globalization.CultureInfo.InvariantCulture));
        position = closing;
    }

    return indices;
}

static void AssertTrue(bool value)
{
    if (!value)
    {
        throw new InvalidOperationException("Expected true.");
    }
}

static void AssertFalse(bool value)
{
    if (value)
    {
        throw new InvalidOperationException("Expected false.");
    }
}

static void AssertEqual<T>(T expected, T actual)
{
    if (!EqualityComparer<T>.Default.Equals(expected, actual))
    {
        throw new InvalidOperationException($"Expected '{expected}', got '{actual}'.");
    }
}

static void AssertCredentialLoadFails(BrowserStorageSyncCredentialStore store)
{
    try
    {
        store.Load();
    }
    catch (InvalidOperationException)
    {
        return;
    }

    throw new InvalidOperationException(
        "Expected loading a corrupt browser sync credential file to throw.");
}

static string CreateTempPath()
{
    return Path.Combine(Path.GetTempPath(), $"actrium-windows-tests-{Guid.NewGuid():N}.json");
}

static string CreateTempDatabasePath()
{
    return Path.Combine(Path.GetTempPath(), $"actrium-windows-tests-{Guid.NewGuid():N}.db");
}

static void DeleteBrowserStoreFiles(string legacyFilePath)
{
    File.Delete(legacyFilePath);
    var databasePath = BrowserStorageDatabase.GetDatabasePathForLegacyFile(legacyFilePath);
    DeleteDatabaseFiles(databasePath);
}

static void DeleteDatabaseFiles(string databasePath)
{
    // Microsoft.Data.Sqlite pools connections by default; on Windows the
    // pooled handles keep the database file locked, so deleting a temp
    // database without draining the pool throws IOException.
    SqliteConnection.ClearAllPools();
    File.Delete(databasePath);
    File.Delete($"{databasePath}-shm");
    File.Delete($"{databasePath}-wal");
}

static string CreateTempDirectoryPath()
{
    return Path.Combine(Path.GetTempPath(), $"actrium-windows-tests-{Guid.NewGuid():N}");
}

static void CreateLegacyBrowserStorageDatabase(string databasePath, int schemaVersion)
{
    using var connection = new SqliteConnection(new SqliteConnectionStringBuilder
    {
        DataSource = databasePath,
        Mode = SqliteOpenMode.ReadWriteCreate,
    }.ToString());
    connection.Open();

    var syncColumns = schemaVersion >= 3
        ? """
          ,
              sync_state TEXT NOT NULL DEFAULT 'local',
              sync_revision INTEGER NOT NULL DEFAULT 0,
              origin_device_id TEXT NOT NULL DEFAULT '',
              last_synced_at INTEGER,
              deleted_at INTEGER
          """
        : string.Empty;
    var tabIdColumn = schemaVersion >= 2
        ? "tab_id TEXT NOT NULL DEFAULT '',"
        : string.Empty;

    ExecuteSql(connection, "PRAGMA foreign_keys = OFF");
    ExecuteSql(connection, """
        CREATE TABLE browser_schema_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )
        """);
    ExecuteSql(connection, $"INSERT INTO browser_schema_meta (key, value) VALUES ('browser_storage_schema_version', '{schemaVersion}')");

    ExecuteSql(connection, $"""
        CREATE TABLE browser_history_pages (
            address TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            visit_count INTEGER NOT NULL DEFAULT 1,
            last_visited_at INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            favicon TEXT{syncColumns}
        )
        """);
    ExecuteSql(connection, $"""
        CREATE TABLE browser_history_visits (
            id TEXT PRIMARY KEY,
            address TEXT NOT NULL,
            title TEXT NOT NULL,
            visited_at INTEGER NOT NULL,
            transition TEXT{syncColumns}
        )
        """);
    ExecuteSql(connection, $"""
        CREATE TABLE browser_bookmark_folders (
            id TEXT PRIMARY KEY,
            parent_id TEXT,
            title TEXT NOT NULL,
            sort_order INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL{syncColumns}
        )
        """);
    ExecuteSql(connection, $"""
        CREATE TABLE browser_bookmarks (
            id TEXT PRIMARY KEY,
            folder_id TEXT,
            title TEXT NOT NULL,
            address TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            sort_order INTEGER NOT NULL DEFAULT 0,
            favicon TEXT,
            is_deleted INTEGER NOT NULL DEFAULT 0{syncColumns}
        )
        """);
    ExecuteSql(connection, $"""
        CREATE TABLE browser_sessions (
            id TEXT PRIMARY KEY,
            active_tab_index INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL{syncColumns}
        )
        """);
    ExecuteSql(connection, $"""
        CREATE TABLE browser_session_tabs (
            session_id TEXT NOT NULL,
            tab_index INTEGER NOT NULL,
            {tabIdColumn}
            title TEXT NOT NULL,
            address TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL{syncColumns},
            PRIMARY KEY (session_id, tab_index)
        )
        """);

    ExecuteSql(connection, $"""
        INSERT INTO browser_history_pages (address, title, visit_count, last_visited_at, created_at, updated_at, favicon)
        VALUES ('https://example.com/history-v{schemaVersion}', 'History v{schemaVersion}', 2, {100 + schemaVersion}, {90 + schemaVersion}, {100 + schemaVersion}, NULL)
        """);
    ExecuteSql(connection, $"""
        INSERT INTO browser_history_visits (id, address, title, visited_at, transition)
        VALUES ('visit-v{schemaVersion}', 'https://example.com/history-v{schemaVersion}', 'History v{schemaVersion}', {100 + schemaVersion}, 'typed')
        """);
    ExecuteSql(connection, $"""
        INSERT INTO browser_bookmarks (id, folder_id, title, address, created_at, updated_at, sort_order, favicon, is_deleted)
        VALUES ('bookmark-v{schemaVersion}', NULL, 'Bookmark v{schemaVersion}', 'https://example.com/bookmark-v{schemaVersion}', {200 + schemaVersion}, {200 + schemaVersion}, 0, NULL, 0)
        """);
    ExecuteSql(connection, $"""
        INSERT INTO browser_sessions (id, active_tab_index, created_at, updated_at)
        VALUES ('default', 0, {300 + schemaVersion}, {300 + schemaVersion})
        """);

    if (schemaVersion >= 2)
    {
        ExecuteSql(connection, $"""
            INSERT INTO browser_session_tabs (session_id, tab_index, tab_id, title, address, created_at, updated_at)
            VALUES ('default', 0, 'tab-v{schemaVersion}', 'Session v{schemaVersion}', 'https://example.com/session-v{schemaVersion}', {300 + schemaVersion}, {300 + schemaVersion})
            """);
    }
    else
    {
        ExecuteSql(connection, $"""
            INSERT INTO browser_session_tabs (session_id, tab_index, title, address, created_at, updated_at)
            VALUES ('default', 0, 'Session v{schemaVersion}', 'https://example.com/session-v{schemaVersion}', {300 + schemaVersion}, {300 + schemaVersion})
            """);
    }
}

static void AssertBrowserStorageV6Shape(string databasePath, int legacyVersion)
{
    AssertEqual("6", QueryScalarString(databasePath, "SELECT value FROM browser_schema_meta WHERE key = 'browser_storage_schema_version'"));
    AssertTrue(TableExists(databasePath, "browser_sync_cursors"));
    AssertTrue(IndexExists(databasePath, "idx_browser_sync_cursors_updated"));
    AssertTrue(IndexExists(databasePath, "idx_browser_session_tabs_tab_id"));

    foreach (var table in new[]
             {
                 "browser_history_pages",
                 "browser_history_visits",
                 "browser_bookmark_folders",
                 "browser_bookmarks",
                 "browser_sessions",
                 "browser_session_tabs",
             })
    {
        AssertTrue(ColumnExists(databasePath, table, "sync_state"));
        AssertTrue(ColumnExists(databasePath, table, "sync_revision"));
        AssertTrue(ColumnExists(databasePath, table, "origin_device_id"));
        AssertTrue(ColumnExists(databasePath, table, "last_synced_at"));
        AssertTrue(ColumnExists(databasePath, table, "deleted_at"));
    }

    AssertTrue(ColumnExists(databasePath, "browser_session_tabs", "tab_id"));
    AssertTrue(ColumnExists(databasePath, "browser_bookmarks", "owner_kind"));
    AssertTrue(ColumnExists(databasePath, "browser_bookmarks", "owner_id"));
    AssertTrue(ColumnExists(databasePath, "browser_sessions", "owner_kind"));
    AssertTrue(ColumnExists(databasePath, "browser_sessions", "owner_id"));
    AssertTrue(ColumnExists(databasePath, "browser_sessions", "surface_kind"));
    AssertTrue(ColumnExists(databasePath, "browser_sessions", "surface_id"));
    AssertEqual(
        "user",
        QueryScalarString(databasePath, $"SELECT owner_kind FROM browser_bookmarks WHERE id = 'bookmark-v{legacyVersion}'"));
    AssertEqual(
        string.Empty,
        QueryScalarString(databasePath, $"SELECT owner_id FROM browser_bookmarks WHERE id = 'bookmark-v{legacyVersion}'"));
    AssertEqual(
        "device",
        QueryScalarString(databasePath, "SELECT owner_kind FROM browser_sessions WHERE id = 'default'"));
    AssertEqual(
        string.Empty,
        QueryScalarString(databasePath, "SELECT owner_id FROM browser_sessions WHERE id = 'default'"));
    AssertEqual(
        "browser",
        QueryScalarString(databasePath, "SELECT surface_kind FROM browser_sessions WHERE id = 'default'"));
    AssertEqual(
        "default",
        QueryScalarString(databasePath, "SELECT surface_id FROM browser_sessions WHERE id = 'default'"));
}

static bool BrowserSyncBatchHasRecord(JsonDocument batch, string recordType, string? recordId = null)
{
    if (!batch.RootElement.TryGetProperty("records", out var records))
    {
        return false;
    }

    foreach (var record in records.EnumerateArray())
    {
        if (!string.Equals(record.GetProperty("recordType").GetString(), recordType, StringComparison.Ordinal))
        {
            continue;
        }

        if (recordId is null || string.Equals(record.GetProperty("recordId").GetString(), recordId, StringComparison.Ordinal))
        {
            return true;
        }
    }

    return false;
}

static bool BrowserSyncBatchHasBookmarkOwner(JsonDocument batch, string recordId, string ownerKind, string ownerId)
{
    if (!batch.RootElement.TryGetProperty("records", out var records))
    {
        return false;
    }

    foreach (var record in records.EnumerateArray())
    {
        if (!string.Equals(record.GetProperty("recordType").GetString(), "bookmark", StringComparison.Ordinal)
            || !string.Equals(record.GetProperty("recordId").GetString(), recordId, StringComparison.Ordinal)
            || !record.TryGetProperty("payload", out var payload))
        {
            continue;
        }

        return string.Equals(payload.GetProperty("ownerKind").GetString(), ownerKind, StringComparison.Ordinal)
            && string.Equals(payload.GetProperty("ownerId").GetString(), ownerId, StringComparison.Ordinal);
    }

    return false;
}

static bool BrowserSyncBatchHasDeletedBookmark(JsonDocument batch, string recordId)
{
    if (!batch.RootElement.TryGetProperty("records", out var records))
    {
        return false;
    }

    foreach (var record in records.EnumerateArray())
    {
        if (!string.Equals(record.GetProperty("recordType").GetString(), "bookmark", StringComparison.Ordinal)
            || !string.Equals(record.GetProperty("recordId").GetString(), recordId, StringComparison.Ordinal))
        {
            continue;
        }

        return record.GetProperty("deletedAtUnixSeconds").ValueKind == JsonValueKind.Number
            && record.GetProperty("payload").GetProperty("isDeleted").GetBoolean();
    }

    return false;
}

static bool TableExists(string databasePath, string table)
{
    return string.Equals(
        "1",
        QueryScalarString(
            databasePath,
            $"SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '{table}' LIMIT 1"),
        StringComparison.Ordinal);
}

static bool IndexExists(string databasePath, string index)
{
    return string.Equals(
        "1",
        QueryScalarString(
            databasePath,
            $"SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = '{index}' LIMIT 1"),
        StringComparison.Ordinal);
}

static bool ColumnExists(string databasePath, string table, string column)
{
    using var connection = OpenSqlite(databasePath);
    using var command = connection.CreateCommand();
    command.CommandText = $"PRAGMA table_info({table})";
    using var reader = command.ExecuteReader();
    while (reader.Read())
    {
        if (string.Equals(reader.GetString(1), column, StringComparison.OrdinalIgnoreCase))
        {
            return true;
        }
    }

    return false;
}

static string? QueryScalarString(string databasePath, string sql)
{
    using var connection = OpenSqlite(databasePath);
    using var command = connection.CreateCommand();
    command.CommandText = sql;
    return Convert.ToString(command.ExecuteScalar());
}

static SqliteConnection OpenSqlite(string databasePath)
{
    var connection = new SqliteConnection(new SqliteConnectionStringBuilder
    {
        DataSource = databasePath,
        Mode = SqliteOpenMode.ReadWrite,
    }.ToString());
    connection.Open();
    return connection;
}

static void ExecuteSql(SqliteConnection connection, string sql)
{
    using var command = connection.CreateCommand();
    command.CommandText = sql;
    command.ExecuteNonQuery();
}

sealed class FakeBrowserStorageSyncTransport : IBrowserStorageSyncTransport
{
    public FakeBrowserStorageSyncTransport(string responseJson, int statusCode = 200)
    {
        ResponseJson = responseJson;
        StatusCode = statusCode;
    }

    public string ResponseJson { get; set; }
    public int StatusCode { get; set; }
    public BrowserStorageSyncHttpRequest? LastRequest { get; private set; }

    public Task<BrowserStorageSyncHttpResponse> SendAsync(
        BrowserStorageSyncHttpRequest request,
        CancellationToken cancellationToken = default)
    {
        LastRequest = request;
        return Task.FromResult(new BrowserStorageSyncHttpResponse(StatusCode, ResponseJson));
    }
}

sealed class FakeBrowserStorageSyncCredentialsProvider(
    BrowserStorageSyncCredentials? credentials) : IBrowserStorageSyncCredentialsProvider
{
    public Task<BrowserStorageSyncCredentials?> GetCredentialsAsync(
        CancellationToken cancellationToken = default)
    {
        return Task.FromResult(credentials);
    }
}
