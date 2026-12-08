#if ACTRIUM_CORE_BINDINGS
using Microsoft.Data.Sqlite;
using uniffi.actrium_core;
using Core = uniffi.actrium_core.ActriumCoreMethods;
#endif

namespace Actrium.Windows;

internal sealed partial class BrowserStorageDatabase
{
#if ACTRIUM_CORE_BINDINGS
    private static readonly Lazy<CoreHistoryRepositorySqlInfo> AppHistorySql = new(Core.CoreHistoryRepositorySql);
    private static readonly Lazy<CoreBookmarkRepositorySqlInfo> AppBookmarkSql = new(Core.CoreBookmarkRepositorySql);

    public IReadOnlyList<BrowserHistoryVisit> LoadAppHistoryVisits(int limit)
    {
        using var connection = OpenInitializedConnection();
        using var command = CreateCommand(connection, null, AppHistorySql.Value.selectRecent, limit);
        using var reader = command.ExecuteReader();
        var visits = new List<BrowserHistoryVisit>();
        while (reader.Read())
        {
            visits.Add(new BrowserHistoryVisit(reader.GetString(0), reader.GetString(2), reader.GetString(1), reader.GetInt64(4)));
        }
        return visits;
    }

    public bool RecordAppHistoryVisit(BrowserHistoryItemSnapshot item)
    {
        var values = Core.CoreHistoryInsertVisitParams(Guid.NewGuid().ToString("N"), item.Title,
            item.Address, null, item.VisitedAtUnixSeconds);
        using var connection = OpenInitializedConnection();
        using var command = CreateCommand(connection, null, AppHistorySql.Value.insertVisit, AppSqlValues(values));
        return command.ExecuteNonQuery() > 0;
    }

    public bool DeleteAppHistory(string address, string? visitId = null)
    {
        using var connection = OpenInitializedConnection();
        if (visitId is null)
        {
            using var delete = CreateCommand(connection, null, "DELETE FROM history WHERE app_url = ?", address);
            return delete.ExecuteNonQuery() > 0;
        }

        using var transaction = connection.BeginTransaction();
        using var lookup = CreateCommand(connection, transaction,
            "SELECT 1 FROM history WHERE app_url = ? AND id = ?", address, visitId);
        if (lookup.ExecuteScalar() is null)
            return false;
        using var command = CreateCommand(connection, transaction, AppHistorySql.Value.deleteById, visitId);
        var removed = command.ExecuteNonQuery() > 0;
        transaction.Commit();
        return removed;
    }

    public IReadOnlyList<BrowserBookmarkItemSnapshot> LoadAppBookmarks()
    {
        using var connection = OpenInitializedConnection();
        using var command = CreateCommand(connection, null, AppBookmarkSql.Value.selectAll);
        using var reader = command.ExecuteReader();
        var items = new List<BrowserBookmarkItemSnapshot>();
        while (reader.Read())
        {
            items.Add(new BrowserBookmarkItemSnapshot(reader.GetString(1), reader.GetString(2), reader.GetInt64(4)));
        }
        return items;
    }

    public bool AddOrUpdateAppBookmark(BrowserBookmarkItemSnapshot item)
    {
        using var connection = OpenInitializedConnection();
        using var transaction = connection.BeginTransaction();
        var id = FindAppBookmarkId(connection, transaction, item.Address);
        var bookmark = new CoreBookmarkInfo(id ?? Guid.NewGuid().ToString("N"), item.Title, item.Address,
            null, item.CreatedAtUnixSeconds, null, null, null, null);
        var sql = id is null ? AppBookmarkSql.Value.insertBookmark : AppBookmarkSql.Value.updateBookmark;
        var values = id is null ? Core.CoreBookmarkInsertParams(bookmark) : Core.CoreBookmarkUpdateParams(bookmark);
        using var command = CreateCommand(connection, transaction, sql, AppSqlValues(values));
        var saved = command.ExecuteNonQuery() > 0;
        transaction.Commit();
        return saved;
    }

    public bool DeleteAppBookmark(string address)
    {
        using var connection = OpenInitializedConnection();
        using var transaction = connection.BeginTransaction();
        var id = FindAppBookmarkId(connection, transaction, address);
        if (id is null)
            return false;
        using var command = CreateCommand(connection, transaction, AppBookmarkSql.Value.deleteById, id);
        var removed = command.ExecuteNonQuery() > 0;
        transaction.Commit();
        return removed;
    }

    private static string? FindAppBookmarkId(SqliteConnection connection, SqliteTransaction transaction, string address)
    {
        using var query = CreateCommand(connection, transaction, AppBookmarkSql.Value.selectByAppUrl, address);
        return query.ExecuteScalar() as string;
    }

    private static object?[] AppSqlValues(IEnumerable<CoreSqlValueInfo> values) => values.Select(value => value.kind switch
    {
        "text" => (object?)value.text,
        "integer" => value.integer,
        "null" => null,
        _ => throw new InvalidDataException($"Unexpected local library SQL parameter type '{value.kind}'."),
    }).ToArray();

    private static void InitializeAppLibrary(SqliteConnection connection)
    {
        // Earlier versions could download app bookmarks after the first migration.
        const string migration = "windows_local_app_library_v2";
        using var exists = CreateCommand(connection, null, "SELECT 1 FROM browser_schema_meta WHERE key = ?", migration);
        if (exists.ExecuteScalar() is not null)
            return;

        connection.CreateFunction<string, string?>("local_app_address",
            address => ActrAddressInput.TryGetLocalRecordAddress(address, out var normalized) ? normalized : null,
            isDeterministic: true);
        using var transaction = connection.BeginTransaction();
        using var schema = CreateCommand(connection, transaction, AppLibrarySchema);
        schema.ExecuteNonQuery();
        using var move = CreateCommand(connection, transaction, MoveAppRecordsSql);
        move.ExecuteNonQuery();
        using var complete = CreateCommand(connection, transaction,
            "INSERT OR REPLACE INTO browser_schema_meta (key, value) VALUES (?, '1')", migration);
        complete.ExecuteNonQuery();
        transaction.Commit();
    }

    // These two tables implement the existing Core app-history and app-bookmark SQL contracts.
    private const string AppLibrarySchema = """
        CREATE TABLE IF NOT EXISTS history (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            app_url TEXT,
            app_id TEXT,
            visit_time INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_history_time ON history(visit_time DESC);

        CREATE TABLE IF NOT EXISTS bookmarks (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            app_url TEXT,
            app_id TEXT,
            created_at INTEGER NOT NULL,
            last_used_at INTEGER,
            publisher TEXT,
            notes TEXT,
            favicon TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_bookmarks_app_url ON bookmarks(app_url);
        """;

    // Move records written by earlier Windows builds before the sync reader can see them.
    private const string MoveAppRecordsSql = """
        INSERT OR IGNORE INTO history (id, title, app_url, visit_time)
        SELECT visit.id, visit.title, local_app_address(visit.address), visit.visited_at
        FROM browser_history_visits AS visit JOIN browser_history_pages AS page ON page.address = visit.address
        WHERE visit.deleted_at IS NULL AND page.deleted_at IS NULL AND local_app_address(visit.address) IS NOT NULL;

        INSERT OR IGNORE INTO history (id, title, app_url, visit_time)
        SELECT lower(hex(randomblob(16))), page.title, local_app_address(page.address), page.last_visited_at
        FROM browser_history_pages AS page
        WHERE page.deleted_at IS NULL AND local_app_address(page.address) IS NOT NULL
        AND NOT EXISTS (SELECT 1 FROM browser_history_visits AS visit WHERE visit.address = page.address AND visit.deleted_at IS NULL);

        INSERT OR IGNORE INTO bookmarks (id, title, app_url, created_at, favicon)
        SELECT legacy.id, legacy.title, local_app_address(legacy.address), legacy.created_at, legacy.favicon
        FROM browser_bookmarks AS legacy
        WHERE legacy.is_deleted = 0 AND legacy.deleted_at IS NULL AND local_app_address(legacy.address) IS NOT NULL
        AND NOT EXISTS (SELECT 1 FROM bookmarks WHERE app_url = local_app_address(legacy.address) COLLATE NOCASE);

        DELETE FROM browser_history_visits WHERE local_app_address(address) IS NOT NULL;
        DELETE FROM browser_history_pages WHERE local_app_address(address) IS NOT NULL;
        DELETE FROM browser_bookmarks WHERE local_app_address(address) IS NOT NULL;
        """;
#else
    public IReadOnlyList<BrowserHistoryVisit> LoadAppHistoryVisits(int limit) => [];
    public bool RecordAppHistoryVisit(BrowserHistoryItemSnapshot item) => false;
    public bool DeleteAppHistory(string address, string? visitId = null) => false;
    public IReadOnlyList<BrowserBookmarkItemSnapshot> LoadAppBookmarks() => [];
    public bool AddOrUpdateAppBookmark(BrowserBookmarkItemSnapshot item) => false;
    public bool DeleteAppBookmark(string address) => false;
#endif
}
