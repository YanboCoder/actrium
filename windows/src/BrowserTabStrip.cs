using System.Drawing;
using System.Drawing.Drawing2D;
using System.Windows.Forms;

namespace Actrium.Windows;

internal sealed class BrowserTabStrip : Panel
{
    private readonly ContextMenuStrip tabMenu = new();
    private readonly System.Windows.Forms.Timer edgeScroll = new() { Interval = 60 };
    private IReadOnlyList<BrowserTabHeader> tabs = [];
    private Rectangle[] slots = [];
    private BrowserTheme theme = BrowserTheme.Light;
    private Guid? activeTabId;
    private Guid? pressedTabId;
    private Guid? menuTabId;
    private Point pressPoint;
    private bool dragging;
    private int dropIndex;
    private int offset;

    public event EventHandler<BrowserTabRequestedEventArgs>? TabSelected;
    public event EventHandler<BrowserTabRequestedEventArgs>? TabCloseRequested;
    public event EventHandler<BrowserTabRequestedEventArgs>? OtherTabsCloseRequested;
    public event EventHandler<BrowserTabMoveEventArgs>? TabMoveRequested;
    public event EventHandler? ActiveBoundsChanged;

    public BrowserTabStrip()
    {
        AccessibleRole = AccessibleRole.PageTabList;
        AccessibleName = BrowserStrings.Get("tab.list");
        SetStyle(ControlStyles.UserPaint | ControlStyles.OptimizedDoubleBuffer
            | ControlStyles.AllPaintingInWmPaint | ControlStyles.ResizeRedraw, true);
        tabMenu.Items.Add(BrowserStrings.Get("menu.closeTab"), null, (_, _) => RequestMenuClose(otherTabs: false));
        tabMenu.Items.Add(BrowserStrings.Get("menu.closeOtherTabs"), null, (_, _) => RequestMenuClose(otherTabs: true));
        edgeScroll.Tick += (_, _) => ScrollDuringDrag();
    }

    public Rectangle ActiveBounds
    {
        get
        {
            var index = FindTab(activeTabId);
            return index >= 0 && index < slots.Length ? VisibleSlot(index) : Rectangle.Empty;
        }
    }

    public void ApplyTheme(BrowserTheme palette)
    {
        theme = palette;
        BackColor = palette.BarBackground;
        Font = BrowserThemeManager.Instance.GetUiFont(DeviceDpi);
        ArrangeTabs(reveal: true);
    }

    public void UpdateTabs(IReadOnlyList<BrowserTabHeader> nextTabs, Guid? selected)
    {
        var reveal = activeTabId != selected;
        tabs = nextTabs;
        activeTabId = selected;
        ArrangeTabs(reveal);
    }

    public void RevealActiveTab() => ArrangeTabs(reveal: true);

    private void ArrangeTabs(bool reveal)
    {
        var preferred = tabs.Select(tab => TextRenderer.MeasureText(tab.Title, Font).Width + Scale(48)).ToArray();
        var widths = BrowserToolbarLayoutPolicy.TabWidths(preferred, FindTab(activeTabId), Width, DeviceDpi);
        var gap = BrowserToolbarLayoutPolicy.TabGap(DeviceDpi);
        var height = Scale(BrowserTheme.Metrics.TabRowHeight);
        var left = 0;
        slots = new Rectangle[widths.Length];
        for (var index = 0; index < widths.Length; index++)
        {
            slots[index] = new Rectangle(left, (Height - height) / 2, widths[index], height);
            left += widths[index] + gap;
        }

        if (reveal && FindTab(activeTabId) is var active && active >= 0)
            offset = BrowserToolbarLayoutPolicy.RevealOffset(offset, Width, ContentWidth, slots[active]);
        SetOffset(offset);
    }

    private int ContentWidth => slots.Length == 0 ? 0 : slots[^1].Right;
    private int Scale(int value) => BrowserTheme.Metrics.Scale(value, DeviceDpi);

    private int FindTab(Guid? id)
    {
        for (var index = 0; index < tabs.Count; index++)
        {
            if (tabs[index].Id == id)
                return index;
        }
        return -1;
    }

    private Rectangle VisibleSlot(int index)
    {
        var bounds = slots[index];
        bounds.Offset(-offset, 0);
        return bounds;
    }

    private int HitTest(Point point)
    {
        for (var index = 0; index < slots.Length; index++)
        {
            if (VisibleSlot(index).Contains(point))
                return index;
        }
        return -1;
    }

    private void SetOffset(int value)
    {
        offset = Math.Clamp(value, 0, Math.Max(0, ContentWidth - Width));
        ActiveBoundsChanged?.Invoke(this, EventArgs.Empty);
        Invalidate();
    }

    protected override void OnSizeChanged(EventArgs args)
    {
        base.OnSizeChanged(args);
        ArrangeTabs(reveal: true);
    }

    protected override void OnPaint(PaintEventArgs args)
    {
        base.OnPaint(args);
        args.Graphics.SmoothingMode = SmoothingMode.AntiAlias;
        var hover = HitTest(PointToClient(MousePosition));
        for (var index = 0; index < slots.Length; index++)
        {
            var bounds = VisibleSlot(index);
            if (bounds.IntersectsWith(args.ClipRectangle))
                DrawTab(args.Graphics, bounds, tabs[index], hover == index);
        }
        if (dragging && FindTab(pressedTabId) is var source && source >= 0
            && dropIndex < slots.Length && source != dropIndex)
            DrawDropMarker(args.Graphics, source);
    }

    private void DrawTab(Graphics graphics, Rectangle bounds, BrowserTabHeader tab, bool hovered)
    {
        var active = activeTabId == tab.Id;
        using var plate = new SolidBrush(active ? theme.TabActiveBackground : hovered ? theme.ControlHover : theme.SidebarBackground);
        using var outline = new Pen(theme.Border);
        using var path = RoundedTab(Rectangle.Inflate(bounds, -1, -1));
        graphics.FillPath(plate, path);
        if (active)
            graphics.DrawPath(outline, path);

        var iconSize = Scale(15);
        var iconBounds = new Rectangle(bounds.Left + Scale(active ? 53 : 9),
            bounds.Top + (bounds.Height - iconSize) / 2, iconSize, iconSize);
        DrawIdentity(graphics, tab, iconBounds);
        if (active)
            return;

        var title = tab.IsLoading ? BrowserStrings.Format("tab.loadingTitleFormat", tab.Title) : tab.Title;
        var titleBounds = Rectangle.FromLTRB(iconBounds.Right + Scale(6), bounds.Top, bounds.Right - Scale(8), bounds.Bottom);
        TextRenderer.DrawText(graphics, title, Font, titleBounds, theme.BarForeground,
            TextFormatFlags.EndEllipsis | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPrefix | TextFormatFlags.SingleLine);
    }

    private GraphicsPath RoundedTab(Rectangle bounds)
    {
        var diameter = Math.Min(Scale(14), Math.Min(bounds.Width, bounds.Height));
        var path = new GraphicsPath();
        path.AddArc(bounds.Left, bounds.Top, diameter, diameter, 180, 90);
        path.AddArc(bounds.Right - diameter, bounds.Top, diameter, diameter, 270, 90);
        path.AddArc(bounds.Right - diameter, bounds.Bottom - diameter, diameter, diameter, 0, 90);
        path.AddArc(bounds.Left, bounds.Bottom - diameter, diameter, diameter, 90, 90);
        path.CloseFigure();
        return path;
    }

    private void DrawIdentity(Graphics graphics, BrowserTabHeader tab, Rectangle bounds)
    {
        if (tab.Favicon is { } favicon)
        {
            graphics.DrawImage(favicon, bounds);
            return;
        }

        using var pen = new Pen(theme.BarForegroundMuted);
        graphics.DrawEllipse(pen, bounds);
        graphics.DrawEllipse(pen, Rectangle.Inflate(bounds, -bounds.Width / 3, 0));
        graphics.DrawLine(pen, bounds.Left, bounds.Top + bounds.Height / 2, bounds.Right, bounds.Top + bounds.Height / 2);
    }

    private void DrawDropMarker(Graphics graphics, int source)
    {
        var bounds = VisibleSlot(dropIndex);
        var x = dropIndex < source ? bounds.Left : bounds.Right;
        using var pen = new Pen(theme.Accent, Scale(2));
        graphics.DrawLine(pen, x, bounds.Top + Scale(3), x, bounds.Bottom - Scale(3));
    }

    protected override void OnMouseDown(MouseEventArgs args)
    {
        base.OnMouseDown(args);
        var index = HitTest(args.Location);
        if (index < 0)
            return;

        if (args.Button == MouseButtons.Right)
        {
            ShowTabMenu(tabs[index].Id, args.Location);
            return;
        }
        if (args.Button == MouseButtons.Left)
        {
            pressedTabId = tabs[index].Id;
            pressPoint = args.Location;
            Capture = true;
        }
    }

    protected override void OnMouseMove(MouseEventArgs args)
    {
        base.OnMouseMove(args);
        if (pressedTabId is not null && !dragging)
        {
            var threshold = SystemInformation.DragSize;
            dragging = Math.Abs(args.X - pressPoint.X) >= threshold.Width / 2
                || Math.Abs(args.Y - pressPoint.Y) >= threshold.Height / 2;
            edgeScroll.Enabled = dragging;
        }
        UpdateDragTarget(args.X);
        Invalidate();
    }

    protected override void OnMouseLeave(EventArgs args)
    {
        base.OnMouseLeave(args);
        Invalidate();
    }

    protected override void OnMouseUp(MouseEventArgs args)
    {
        base.OnMouseUp(args);
        var index = HitTest(args.Location);
        if (args.Button == MouseButtons.Middle && index >= 0)
            TabCloseRequested?.Invoke(this, new BrowserTabRequestedEventArgs(tabs[index].Id));
        if (args.Button != MouseButtons.Left || pressedTabId is not Guid id)
            return;

        var move = dragging && ClientRectangle.Contains(args.Location);
        var wasDragging = dragging;
        ResetDrag();
        if (move)
            TabMoveRequested?.Invoke(this, new BrowserTabMoveEventArgs(id, dropIndex));
        else if (!wasDragging && index >= 0 && tabs[index].Id == id)
            TabSelected?.Invoke(this, new BrowserTabRequestedEventArgs(id));
    }

    protected override void OnMouseCaptureChanged(EventArgs args)
    {
        base.OnMouseCaptureChanged(args);
        if (!Capture && pressedTabId is not null)
            ResetDrag();
    }

    private void ResetDrag()
    {
        pressedTabId = null;
        dragging = false;
        edgeScroll.Stop();
        Capture = false;
        Invalidate();
    }

    private void ScrollDuringDrag()
    {
        var pointer = PointToClient(MousePosition);
        if (pointer.Y < 0 || pointer.Y >= Height)
            return;
        var edge = Scale(20);
        var delta = pointer.X < edge ? -edge : pointer.X >= Width - edge ? edge : 0;
        if (delta != 0)
        {
            SetOffset(offset + delta);
            UpdateDragTarget(pointer.X);
        }
    }

    private void UpdateDragTarget(int x)
    {
        if (dragging && FindTab(pressedTabId) is var source && source >= 0)
            dropIndex = BrowserToolbarLayoutPolicy.DropIndex(slots, source, x + offset);
    }

    protected override void OnMouseWheel(MouseEventArgs args)
    {
        base.OnMouseWheel(args);
        if (args is HandledMouseEventArgs handled)
            handled.Handled = true;
        ScrollByWheel(args.Delta);
    }

    public void ScrollByWheel(int delta)
    {
        var amount = (int)(delta / (double)SystemInformation.MouseWheelScrollDelta * Scale(96));
        SetOffset(offset - amount);
    }

    protected override void WndProc(ref Message message)
    {
        const int horizontalWheel = 0x020E;
        if (message.Msg == horizontalWheel)
        {
            ScrollByWheel(-unchecked((short)(message.WParam.ToInt64() >> 16)));
            return;
        }
        base.WndProc(ref message);
    }

    private void ShowTabMenu(Guid tabId, Point location)
    {
        menuTabId = tabId;
        tabMenu.Items[1].Enabled = tabs.Count > 1;
        tabMenu.Show(this, location);
    }

    private void RequestMenuClose(bool otherTabs)
    {
        if (menuTabId is not Guid id)
            return;
        var handler = otherTabs ? OtherTabsCloseRequested : TabCloseRequested;
        handler?.Invoke(this, new BrowserTabRequestedEventArgs(id));
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing)
        {
            edgeScroll.Dispose();
            tabMenu.Dispose();
        }
        base.Dispose(disposing);
    }
}

internal sealed class BrowserTabMoveEventArgs(Guid tabId, int index) : EventArgs
{
    public Guid TabId { get; } = tabId;
    public int Index { get; } = index;
}

// The favicon stays owned by the source BrowserTab.
internal sealed record BrowserTabHeader(Guid Id, string Title, bool IsLoading, Image? Favicon);

internal sealed class BrowserTabRequestedEventArgs(Guid tabId) : EventArgs
{
    public Guid TabId { get; } = tabId;
}
