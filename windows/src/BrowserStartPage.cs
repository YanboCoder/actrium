using System.Drawing;
using System.Globalization;

namespace Actrium.Windows;

internal sealed class BrowserStartPage : Panel
{
    private readonly Panel column = new();
    private readonly Label favoritesHeading = Heading("Favorites");
    private readonly Label recentHeading = Heading("Recently Visited");
    private readonly Label emptyTitle = Heading("Enter a URL", ContentAlignment.MiddleCenter);
    private readonly Label emptyHint = Heading(
        "Your favorites and recent history will appear here", ContentAlignment.MiddleCenter);
    private readonly ToolTip toolTip = new();
    private readonly List<StartPageButton> favorites = [];
    private readonly List<StartPageButton> recent = [];
    private BrowserStartPageContent? content;
    private BrowserTheme theme = BrowserTheme.Light;

    public BrowserStartPage()
    {
        Dock = DockStyle.Fill;
        AutoScroll = true;
        SetStyle(ControlStyles.Selectable, true);
        TabStop = false;
        Visible = false;
        column.Controls.AddRange([favoritesHeading, recentHeading, emptyTitle, emptyHint]);
        Controls.Add(column);
    }

    public event Action<string>? Navigate;

    public void SetContent(BrowserStartPageContent page)
    {
        if (content is { } current && current.Favorites.SequenceEqual(page.Favorites)
            && current.Recent.SequenceEqual(page.Recent))
            return;

        content = page;
        SuspendLayout();
        Populate(favorites, page.Favorites);
        Populate(recent, page.Recent);
        favoritesHeading.Visible = favorites.Count > 0;
        recentHeading.Visible = recent.Count > 0;
        emptyTitle.Visible = emptyHint.Visible = page.IsEmpty;
        AutoScrollPosition = Point.Empty;
        ResumeLayout(performLayout: false);
        PerformLayout();
    }

    public void ApplyTheme(BrowserTheme value)
    {
        theme = value;
        BackColor = column.BackColor = theme.WindowBackground;
        foreach (var heading in new[] { favoritesHeading, recentHeading, emptyTitle, emptyHint })
            heading.ForeColor = heading == emptyHint ? theme.BarForegroundMuted : theme.BarForeground;
        foreach (var card in favorites.Concat(recent))
            card.ApplyTheme(theme);
        PerformLayout();
    }

    protected override void OnLayout(LayoutEventArgs args)
    {
        base.OnLayout(args);
        if (content is not { } page)
            return;

        var horizontalPadding = Scale(40);
        var width = Math.Clamp(ClientSize.Width - horizontalPadding * 2, 1, Scale(900));
        var y = 0;
        if (page.IsEmpty)
        {
            y = Scale(100);
            PlaceLabel(emptyTitle, width, y, 15);
            PlaceLabel(emptyHint, width, y + Scale(33), 10);
            y += Scale(68);
        }
        else
        {
            y = LayoutSection(favoritesHeading, favorites, width, y, 82, 102);
            y = LayoutSection(recentHeading, recent, width, y, 74, 84);
        }
        column.SetBounds(Math.Max(0, (ClientSize.Width - width) / 2), Scale(40) + AutoScrollPosition.Y, width, y);
    }

    private int LayoutSection(Label title, List<StartPageButton> cards, int width, int top, int cellWidth, int cellHeight)
    {
        if (cards.Count == 0)
            return top;

        PlaceLabel(title, width, top, 15);
        var y = top + Scale(40);
        var stepX = Scale(cellWidth + 16);
        var stepY = Scale(cellHeight);
        var columns = Math.Max(1, (width + Scale(16)) / stepX);
        for (var index = 0; index < cards.Count; index++)
            cards[index].SetBounds(index % columns * stepX, y + index / columns * stepY,
                Math.Min(width, Scale(cellWidth)), stepY);
        return y + ((cards.Count - 1) / columns + 1) * stepY + Scale(32);
    }

    private void PlaceLabel(Label label, int width, int top, int pointSize)
    {
        label.Font = BrowserThemeManager.Instance.GetFont(BrowserTheme.UiFontFamily, pointSize, DeviceDpi);
        label.SetBounds(0, top, width, Scale(27));
    }

    private void Populate(List<StartPageButton> cards, IReadOnlyList<BrowserStartPageItem> items)
    {
        foreach (var card in cards)
        {
            toolTip.SetToolTip(card, null);
            card.Dispose();
        }
        cards.Clear();
        foreach (var item in items)
        {
            var card = new StartPageButton(item);
            card.ApplyTheme(theme);
            card.Click += (_, _) => Navigate?.Invoke(item.Address);
            toolTip.SetToolTip(card, item.Title);
            cards.Add(card);
            column.Controls.Add(card);
        }
    }

    private static Label Heading(string text, ContentAlignment alignment = ContentAlignment.MiddleLeft) =>
        new() { Text = text, TextAlign = alignment, AutoEllipsis = true };

    private int Scale(int value) => BrowserTheme.Metrics.Scale(value, DeviceDpi);

    protected override void Dispose(bool disposing)
    {
        if (disposing)
            toolTip.Dispose();
        base.Dispose(disposing);
    }

    private sealed class StartPageButton(BrowserStartPageItem item) : Button
    {
        private static readonly TextFormatFlags TextFlags = TextFormatFlags.HorizontalCenter
            | TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix;
        private BrowserTheme theme = BrowserTheme.Light;

        public void ApplyTheme(BrowserTheme value)
        {
            theme = value;
            AccessibleName = item.Title;
            FlatStyle = FlatStyle.Flat;
            FlatAppearance.BorderSize = 0;
            BackColor = theme.WindowBackground;
            Invalidate();
        }

        protected override void OnPaint(PaintEventArgs args)
        {
            base.OnPaint(args);
            var iconSize = Math.Min(ClientSize.Width, BrowserTheme.Metrics.Scale(56, DeviceDpi));
            var icon = new Rectangle((ClientSize.Width - iconSize) / 2, 0, iconSize, iconSize);
            using var fill = new SolidBrush(theme.CardBackground);
            args.Graphics.FillRectangle(fill, icon);
            var initial = item.Label.Length == 0 ? "?" : StringInfo.GetNextTextElement(item.Label).ToUpperInvariant();
            TextRenderer.DrawText(args.Graphics, initial,
                BrowserThemeManager.Instance.GetFont(BrowserTheme.UiFontFamily, 19, DeviceDpi),
                icon, theme.Accent, TextFlags);
            TextRenderer.DrawText(args.Graphics, item.Label,
                BrowserThemeManager.Instance.GetFont(BrowserTheme.UiFontFamily, 9, DeviceDpi),
                Rectangle.FromLTRB(0, icon.Bottom, ClientSize.Width, ClientSize.Height),
                theme.BarForeground, TextFlags);
        }
    }
}
