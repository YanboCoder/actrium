using System.Drawing;

namespace Actrium.Windows;

internal static class BrowserToolbarLayoutPolicy
{
    public static int ButtonWidth(int dpi) => BrowserTheme.Metrics.Scale(30, dpi);
    public static int ButtonGap(int dpi) => BrowserTheme.Metrics.Scale(8, dpi);
    public static int EdgePadding(int dpi) => BrowserTheme.Metrics.Scale(8, dpi);
    public static int TabGap(int dpi) => BrowserTheme.Metrics.Scale(4, dpi);

    public static int TabStripWidth(int toolbarWidth, int dpi)
    {
        const int actionCount = 3; // New Tab, Tab Overview, Windows app menu
        return Math.Max(0, toolbarWidth - (2 * EdgePadding(dpi))
            - actionCount * (ButtonWidth(dpi) + ButtonGap(dpi)));
    }

    public static int[] TabWidths(IReadOnlyList<int> preferredWidths, int activeIndex, int viewportWidth, int dpi)
    {
        var widths = new int[preferredWidths.Count];
        if (widths.Length == 0)
            return widths;

        var compactWidths = new int[widths.Length];
        var maxWidth = BrowserTheme.Metrics.Scale(230, dpi);
        var preferredMinimum = BrowserTheme.Metrics.Scale(88, dpi);
        for (var index = 0; index < widths.Length; index++)
        {
            var active = index == activeIndex;
            widths[index] = active ? maxWidth : Math.Clamp(preferredWidths[index], preferredMinimum, maxWidth);
            compactWidths[index] = BrowserTheme.Metrics.Scale(active ? 220 : 68, dpi);
        }

        var preferredTotal = widths.Sum();
        var compactTotal = compactWidths.Sum();
        var available = viewportWidth - (widths.Length - 1) * TabGap(dpi);
        if (available >= preferredTotal)
            return widths;
        if (available <= compactTotal)
            return compactWidths;

        var compression = (double)(preferredTotal - available) / (preferredTotal - compactTotal);
        var compressible = 0;
        var previousReduction = 0;
        for (var index = 0; index < widths.Length; index++)
        {
            compressible += widths[index] - compactWidths[index];
            var reduction = (int)Math.Round(compressible * compression);
            widths[index] -= reduction - previousReduction;
            previousReduction = reduction;
        }
        return widths;
    }

    public static int RevealOffset(int offset, int viewportWidth, int contentWidth, Rectangle tab)
    {
        if (tab.Left < offset || tab.Width >= viewportWidth)
            offset = tab.Left;
        else if (tab.Right > offset + viewportWidth)
            offset = tab.Right - viewportWidth;
        return Math.Clamp(offset, 0, Math.Max(0, contentWidth - viewportWidth));
    }

    public static int DropIndex(IReadOnlyList<Rectangle> slots, int sourceIndex, int pointerX)
    {
        var target = 0;
        for (var index = 0; index < slots.Count; index++)
        {
            if (index == sourceIndex)
                continue;
            if (pointerX < slots[index].Left + slots[index].Width / 2)
                break;
            target++;
        }
        return target;
    }
}
