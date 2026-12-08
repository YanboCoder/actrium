namespace Actrium.Windows;

internal static class BrowserHistoryDocumentPolicy
{
    public const string Title = "History";

    private const int PageSize = 200;
    private const long MinDisplayUnixSeconds = 0;
    private const long MaxDisplayUnixSeconds = 253402300799;

    public static string BuildDocument(IReadOnlyList<BrowserHistoryVisit> visits, int pageIndex = 0)
    {
        var today = DateTime.Today;
        return BrowserLocalListDocumentPolicy.BuildDocument(
            new BrowserLocalListDocumentOptions(
                Title,
                "No history yet",
                "data-remove-history",
                "removeHistoryEntry",
                visits
                    .OrderByDescending(visit => visit.VisitedAtUnixSeconds)
                    .Select(visit => BuildHistoryItem(visit, today))
                    .ToList(),
                PageSize,
                pageIndex));
    }

    private static BrowserLocalListDocumentItem BuildHistoryItem(BrowserHistoryVisit visit, DateTime today)
    {
        var time = DateTimeOffset.FromUnixTimeSeconds(
            Math.Clamp(visit.VisitedAtUnixSeconds, MinDisplayUnixSeconds, MaxDisplayUnixSeconds)).LocalDateTime;
        var day = time.ToLongDateString();
        if (time.Date == today)
            day = $"Today – {day}";
        else if (time.Date == today.AddDays(-1))
            day = $"Yesterday – {day}";

        return new BrowserLocalListDocumentItem(
            visit.Title, visit.Address, day, time.ToShortTimeString(), visit.Id);
    }
}
