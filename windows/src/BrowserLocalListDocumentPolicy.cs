using System.Net;
using System.Text.Json;

namespace Actrium.Windows;

internal static class BrowserLocalListDocumentPolicy
{
    public static string BuildDocument(BrowserLocalListDocumentOptions options)
    {
        var title = WebUtility.HtmlEncode(options.Title);
        var emptyMessage = WebUtility.HtmlEncode(options.EmptyMessage);
        var removeAttribute = JsonSerializer.Serialize(options.RemoveAttributeName);
        var removeHostMethod = JsonSerializer.Serialize(options.RemoveHostMethodName);
        var list = string.Concat(options.Items
            .GroupBy(item => item.Section)
            .Select(section => BuildSection(section, options.RemoveAttributeName)));
        var pageControls = options.PageSize is null ? "" : HistoryPageControls;

        return $$"""
        <!doctype html>
        <html>
          <head>
            <meta charset="utf-8">
            <title>{{title}}</title>
            <style>
              {{BrowserDocumentStylePolicy.RootCss}}
              html, body {
                margin: 0;
                font-family: var(--ui-font);
                background: var(--page-background);
                color: var(--page-foreground);
              }
              [hidden] { display: none !important; }
              main { box-sizing: border-box; max-width: 960px; margin: 0 auto; padding: 28px 24px; }
              header, nav, li, a { display: flex; align-items: center; gap: 12px; }
              header { flex-wrap: wrap; justify-content: space-between; margin-bottom: 16px; }
              h1 { font-size: 24px; margin: 0; }
              h2 { font-size: 14px; margin: 0; padding: 12px 14px 6px; }
              section, .empty {
                background: var(--card-background);
                border: 1px solid var(--border);
                border-radius: 8px;
                margin: 0 0 12px;
              }
              ol { padding: 4px 12px; margin: 0; list-style: none; }
              li { min-height: 36px; padding: 3px 0; font-size: 14px; }
              li + li { border-top: 1px solid var(--border); }
              a { color: inherit; text-decoration: none; flex: 1; min-width: 0; padding: 4px; }
              a:hover, button:hover:not(:disabled) { background: var(--hover-background); }
              a strong, .address { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
              a strong { flex-shrink: 0; max-width: 60%; font-weight: 500; }
              time { min-width: 68px; font-size: 12px; }
              .address { font-size: 12px; }
              time, .address, .empty, [data-page-number] { color: var(--muted-foreground); }
              .empty { padding: 14px; }
              button {
                background: transparent;
                border: 0;
                border-radius: 4px;
                color: inherit;
                cursor: pointer;
                font: inherit;
                padding: 6px 8px;
              }
              button:disabled { color: var(--disabled-foreground); cursor: default; }
            </style>
          </head>
          <body>
            <main data-page-size="{{options.PageSize}}" data-page-index="{{options.PageIndex}}">
              <header><h1>{{title}}</h1>{{pageControls}}</header>
              <div data-list>{{list}}</div>
              <p class="empty" data-empty hidden>{{emptyMessage}}</p>
              <p role="status" data-action-error hidden></p>
            </main>
            <script>
              (() => {
                const list = document.querySelector("[data-list]");
                const { pageSize: size, pageIndex } = document.querySelector("main").dataset;
                const pageSize = Number(size);
                const pager = document.querySelector("nav");
                const newer = document.querySelector("[data-newer]");
                const older = document.querySelector("[data-older]");
                const pageNumber = document.querySelector("[data-page-number]");
                const empty = document.querySelector("[data-empty]");
                const error = document.querySelector("[data-action-error]");
                const removeAttribute = {{removeAttribute}};
                const removeHostMethod = {{removeHostMethod}};
                let page = Number(pageIndex);

                for (const link of list.querySelectorAll("a")) {
                  link.querySelector(".address").textContent = link.getAttribute("href");
                }

                const renderPage = () => {
                  const sections = Array.from(list.querySelectorAll("section"));
                  const rows = Array.from(list.querySelectorAll("li"));
                  empty.hidden = rows.length > 0;
                  if (!pager) return;

                  const count = Math.max(1, Math.ceil(rows.length / pageSize));
                  page = Math.min(Math.max(0, page), count - 1);
                  rows.forEach((row, index) => {
                    row.hidden = Math.floor(index / pageSize) !== page;
                  });
                  for (const section of sections) {
                    section.hidden = !section.querySelector("li:not([hidden])");
                  }
                  pager.hidden = count <= 1;
                  newer.disabled = page === 0;
                  older.disabled = page + 1 === count;
                  pageNumber.textContent = (page + 1) + " / " + count;
                };

                const changePage = async index => {
                  page = index;
                  renderPage();
                  try {
                    await window.actriumHost?.setHistoryPage(page);
                  } catch (cause) {
                    error.textContent = cause?.message || "Could not save the history page position.";
                    error.hidden = false;
                  }
                };
                newer?.addEventListener("click", () => changePage(page - 1));
                older?.addEventListener("click", () => changePage(page + 1));
                renderPage();

                list.addEventListener("click", async event => {
                  const target = event.target;
                  const link = target.closest("a");
                  if (link && window.actriumHost) {
                    event.preventDefault();
                    error.hidden = true;
                    try {
                      await window.actriumHost.openTab({ url: link.getAttribute("href") });
                    } catch (cause) {
                      error.textContent = cause?.message || "Could not open the item.";
                      error.hidden = false;
                    }
                    return;
                  }

                  const button = target.closest("button[" + removeAttribute + "]");
                  if (!button) return;

                  const row = button.closest("li");
                  const section = row.closest("section");
                  const address = row.querySelector("a").getAttribute("href");
                  const visitId = button.getAttribute(removeAttribute) || undefined;
                  button.disabled = true;
                  error.hidden = true;
                  error.textContent = "Could not remove the item.";
                  try {
                    const removed = await window.actriumHost[removeHostMethod]({ address, visitId });
                    if (removed) {
                      row.remove();
                      if (!section.querySelector("li")) section.remove();
                      renderPage();
                      return;
                    }
                  } catch (cause) {
                    error.title = cause?.message || "";
                  }
                  error.hidden = false;
                  button.disabled = false;
                });
              })();
            </script>
          </body>
        </html>
        """;
    }

    private const string HistoryPageControls = """
        <nav aria-label="History pages" hidden>
          <button type="button" data-newer aria-label="Newer history">Newer</button>
          <span data-page-number aria-live="polite"></span>
          <button type="button" data-older aria-label="Older history">Older</button>
        </nav>
        """;

    private static string BuildSection(IGrouping<string?, BrowserLocalListDocumentItem> section, string removeAttribute)
    {
        var heading = section.Key is null ? "" : $"<h2>{WebUtility.HtmlEncode(section.Key)}</h2>";
        return $"<section>{heading}<ol>{string.Concat(section.Select(item => BuildItem(item, removeAttribute)))}</ol></section>";
    }

    private static string BuildItem(BrowserLocalListDocumentItem item, string removeAttribute)
    {
        if (!Uri.TryCreate(item.Address, UriKind.Absolute, out var uri))
            return "";

        string linkAddress;
        if (uri.Scheme == "actr")
        {
            if (!ActrAddressInput.TryGetRestoreAddress(item.Address, out linkAddress))
                return "";
        }
        else if (uri.Scheme is "http" or "https" or "file")
        {
            linkAddress = uri.UserInfo.Length == 0
                ? item.Address
                : new UriBuilder(uri) { UserName = "", Password = "" }.Uri.AbsoluteUri;
        }
        else
        {
            return "";
        }

        var title = WebUtility.HtmlEncode(item.Title);
        var address = WebUtility.HtmlEncode(linkAddress);
        var visitId = WebUtility.HtmlEncode(item.VisitId ?? "");
        var time = item.Time is null ? "" : $"<time>{WebUtility.HtmlEncode(item.Time)}</time>";
        return $$"""
        <li>
          {{time}}
          <a href="{{address}}" target="_blank" rel="noopener"><strong>{{title}}</strong><span class="address"></span></a>
          <button type="button" {{removeAttribute}}="{{visitId}}" aria-label="Remove {{title}}">Remove</button>
        </li>
        """;
    }
}

internal sealed record BrowserLocalListDocumentOptions(
    string Title,
    string EmptyMessage,
    string RemoveAttributeName,
    string RemoveHostMethodName,
    IReadOnlyList<BrowserLocalListDocumentItem> Items,
    int? PageSize = null,
    int PageIndex = 0);

internal sealed record BrowserLocalListDocumentItem(
    string Title,
    string Address,
    string? Section = null,
    string? Time = null,
    string? VisitId = null);
