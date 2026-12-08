namespace Actrium.Windows;

internal static class BrowserStartPagePolicy
{
    public const string Title = "New Tab";

    public static BrowserStartPageContent Create(
        IReadOnlyList<BrowserBookmarkItemSnapshot> bookmarks,
        IReadOnlyList<BrowserHistoryItemSnapshot> history)
    {
        var favorites = new List<BrowserStartPageItem>();
        foreach (var item in bookmarks)
        {
            if (BrowserBookmarkStore.TryNormalizeBookmarkAddress(item.Address, out var address))
                favorites.Add(new BrowserStartPageItem(item.Title, item.Title, address));
            if (favorites.Count == 16)
                break;
        }

        var recent = new List<BrowserStartPageItem>();
        foreach (var item in history)
        {
            if (BrowserHistoryStore.TryNormalizeHistoryAddress(item.Address, out var address))
                recent.Add(new BrowserStartPageItem(item.Title, GetRecentLabel(item.Title, address), address));
            if (recent.Count == 10)
                break;
        }

        return new BrowserStartPageContent(favorites, recent);
    }

    private static string GetRecentLabel(string title, string address)
    {
        var uri = new Uri(address);
        if (uri.Scheme is not ("http" or "https"))
            return title;
        return uri.Host.StartsWith("www.", StringComparison.OrdinalIgnoreCase) ? uri.Host[4..] : uri.Host;
    }
}

internal sealed record BrowserStartPageItem(string Title, string Label, string Address);

internal sealed record BrowserStartPageContent(
    IReadOnlyList<BrowserStartPageItem> Favorites,
    IReadOnlyList<BrowserStartPageItem> Recent)
{
    public bool IsEmpty => Favorites.Count == 0 && Recent.Count == 0;
}
