namespace Actrium.Windows;

internal static class BrowserBookmarksDocumentPolicy
{
    public const string Title = "Bookmarks";

    public static string BuildDocument(IReadOnlyList<BrowserBookmarkItemSnapshot> items)
    {
        return BrowserLocalListDocumentPolicy.BuildDocument(
            new BrowserLocalListDocumentOptions(
                Title,
                "No bookmarks yet",
                "data-remove-bookmark",
                "removeBookmark",
                items
                    .OrderByDescending(item => item.CreatedAtUnixSeconds)
                    .Select(item => new BrowserLocalListDocumentItem(item.Title, item.Address))
                    .ToList()));
    }
}
