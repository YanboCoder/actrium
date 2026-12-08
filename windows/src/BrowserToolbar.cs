using System.Drawing;
using System.Drawing.Text;
using System.Windows.Forms;

namespace Actrium.Windows;

/// <summary>
/// Compact browser header. Navigation and the address field occupy the
/// selected tab, with window-level actions at the right of the strip.
/// </summary>
internal sealed class BrowserToolbar : UserControl
{
    private readonly BrowserThemedButton newTabButton;
    private readonly BrowserThemedButton overviewButton;
    private readonly BrowserThemedButton backButton;
    private readonly BrowserThemedButton forwardButton;
    private readonly BrowserThemedButton reloadStopButton;
    private readonly BrowserThemedButton bookmarkButton;
    private readonly BrowserThemedButton closeTabButton;
    private readonly BrowserThemedButton menuButton;
    private readonly BrowserThemedBorderPanel addressPanel;
    private readonly TextBox addressBox;
    private readonly ToolTip toolTip;
    private BrowserTheme theme = BrowserTheme.Light;
    private bool isBookmarked;
    private bool isOverviewActive;

    public event EventHandler? NewTabRequested;
    public event EventHandler? OverviewToggleRequested;
    public event EventHandler? CloseActiveTabRequested;
    public event EventHandler? BackRequested;
    public event EventHandler? ForwardRequested;
    // One button serves reload and stop (Chrome behavior): the shell's
    // routed handler resolves which command applies to the loading state,
    // so the toolbar keeps a single contract event for both.
    public event EventHandler? ReloadRequested;
    public event EventHandler? BookmarkRequested;
    public event EventHandler? MenuRequested;
    public event EventHandler<BrowserAddressRequestedEventArgs>? AddressRequested;

    public BrowserTabStrip TabStrip { get; } = new();

    public BrowserToolbar()
    {
        AutoScaleMode = AutoScaleMode.Dpi;
        Dock = DockStyle.Top;

        toolTip = new ToolTip();
        newTabButton = CreateGlyphButton(BrowserGlyphs.Get(BrowserMenuCommand.NewTab), "toolbar.tooltip.newTab");
        overviewButton = CreateGlyphButton(BrowserGlyphs.Get(BrowserMenuCommand.ToggleTabOverview), "toolbar.tooltip.tabOverview");
        backButton = CreateGlyphButton(BrowserGlyphs.Get(BrowserMenuCommand.Back), "toolbar.tooltip.back");
        forwardButton = CreateGlyphButton(BrowserGlyphs.Get(BrowserMenuCommand.Forward), "toolbar.tooltip.forward");
        reloadStopButton = CreateGlyphButton(BrowserGlyphs.Get(BrowserMenuCommand.Reload), "toolbar.tooltip.reload");
        bookmarkButton = CreateGlyphButton(BrowserGlyphs.Get(BrowserMenuCommand.BookmarkPage), "toolbar.tooltip.bookmark");
        closeTabButton = CreateGlyphButton(BrowserGlyphs.Stop, "toolbar.tooltip.closeTab");
        menuButton = CreateGlyphButton(BrowserGlyphs.AppMenu, "toolbar.tooltip.menu");

        addressBox = new TextBox
        {
            BorderStyle = BorderStyle.None,
            AccessibleName = BrowserStrings.Get("toolbar.address"),
            PlaceholderText = BrowserStrings.Get("toolbar.addressPlaceholder"),
        };
        addressPanel = new BrowserThemedBorderPanel(addressBox, drawBorder: false);

        Controls.Add(TabStrip);
        Controls.Add(newTabButton);
        Controls.Add(overviewButton);
        Controls.Add(menuButton);
        TabStrip.Controls.AddRange([backButton, forwardButton, addressPanel, reloadStopButton, bookmarkButton, closeTabButton]);
        TabStrip.ActiveBoundsChanged += (_, _) => LayoutActiveTab();
        TabStrip.MouseMove += (_, _) => LayoutActiveTab();
        foreach (var control in new Control[] { TabStrip, addressBox, addressPanel, backButton,
            forwardButton, reloadStopButton, bookmarkButton, closeTabButton })
        {
            control.MouseEnter += (_, _) => LayoutActiveTab();
            control.MouseLeave += (_, _) => LayoutActiveTab();
            if (control != TabStrip)
                control.MouseWheel += (_, args) => TabStrip.ScrollByWheel(args.Delta);
        }

        newTabButton.Click += (_, _) => NewTabRequested?.Invoke(this, EventArgs.Empty);
        overviewButton.Click += (_, _) => OverviewToggleRequested?.Invoke(this, EventArgs.Empty);
        closeTabButton.Click += (_, _) => CloseActiveTabRequested?.Invoke(this, EventArgs.Empty);
        backButton.Click += (_, _) => BackRequested?.Invoke(this, EventArgs.Empty);
        forwardButton.Click += (_, _) => ForwardRequested?.Invoke(this, EventArgs.Empty);
        reloadStopButton.Click += (_, _) => ReloadRequested?.Invoke(this, EventArgs.Empty);
        bookmarkButton.Click += (_, _) => BookmarkRequested?.Invoke(this, EventArgs.Empty);
        menuButton.Click += (_, _) => MenuRequested?.Invoke(this, EventArgs.Empty);
        addressBox.KeyDown += OnAddressKeyDown;

        ApplyTheme(BrowserTheme.Light);
        SetNavigationState(canGoBack: false, canGoForward: false, isLoading: false);
        SetBookmarkState(canBookmark: false, isBookmarked: false);
        SetOverviewActive(false);
    }

    /// <summary>Applies palette, typography and DPI-scaled metrics in one pass.</summary>
    public void ApplyTheme(BrowserTheme theme)
    {
        this.theme = theme;
        var dpi = DeviceDpi;
        var barHeight = BrowserTheme.Metrics.Scale(BrowserTheme.Metrics.ToolbarHeight, dpi);
        Height = barHeight;
        MinimumSize = new Size(0, barHeight);
        BackColor = theme.BarBackground;

        var glyphFont = GetGlyphFont(dpi);
        foreach (var button in new[]
        {
            newTabButton, overviewButton, backButton, forwardButton,
            reloadStopButton, bookmarkButton, closeTabButton, menuButton,
        })
        {
            button.Font = glyphFont;
            button.ApplyTheme(theme);
        }

        foreach (var button in new[] { backButton, forwardButton, reloadStopButton, bookmarkButton, closeTabButton })
            button.RestingBackground = theme.TabActiveBackground;
        UpdateBookmarkButton();
        UpdateOverviewButton();

        addressBox.Font = BrowserThemeManager.Instance.GetUiFont(dpi);
        addressPanel.ApplyTheme(theme);
        TabStrip.ApplyTheme(theme);
        LayoutHeader();
    }

    public void SetAddress(string address, bool replaceInput = false)
    {
        if (replaceInput || !addressBox.Focused)
        {
            addressBox.Text = address;
        }
    }

    /// <summary>
    /// Loading indication is the reload-to-stop button flip (glyph and
    /// tooltip); the tab strip also reflects per-tab loading state.
    /// </summary>
    public void SetNavigationState(bool canGoBack, bool canGoForward, bool isLoading)
    {
        backButton.Enabled = canGoBack;
        forwardButton.Enabled = canGoForward;
        var command = isLoading ? BrowserMenuCommand.Stop : BrowserMenuCommand.Reload;
        reloadStopButton.Text = BrowserGlyphs.Get(command).ToString();
        toolTip.SetToolTip(
            reloadStopButton,
            BrowserStrings.Get(isLoading ? "toolbar.tooltip.stop" : "toolbar.tooltip.reload"));
    }

    /// <summary>Star state: outline to add, accent-filled to remove.</summary>
    public void SetBookmarkState(bool canBookmark, bool isBookmarked)
    {
        bookmarkButton.Enabled = canBookmark;
        this.isBookmarked = isBookmarked;
        UpdateBookmarkButton();
    }

    /// <summary>
    /// Overview toggle state: an accent glyph on a pressed surface while
    /// the overview overlay is open, so the toolbar reflects it like a
    /// latched Chrome toolbar action.
    /// </summary>
    public void SetOverviewActive(bool isActive)
    {
        isOverviewActive = isActive;
        UpdateOverviewButton();
    }

    public void FocusAddress()
    {
        TabStrip.RevealActiveTab();
        addressBox.Focus();
        addressBox.SelectAll();
    }

    /// <summary>
    /// Drops the compact app menu below its ellipsis button, right-aligned
    /// to the button edge like the Chrome/Edge three-dot menu.
    /// </summary>
    public void ShowAppMenu(ContextMenuStrip menu)
    {
        menu.Show(
            menuButton,
            new Point(menuButton.Width, menuButton.Height),
            ToolStripDropDownDirection.BelowLeft);
    }

    protected override void OnResize(EventArgs args)
    {
        base.OnResize(args);
        LayoutHeader();
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing)
        {
            toolTip.Dispose();
        }

        base.Dispose(disposing);
    }

    private void LayoutHeader()
    {
        var dpi = DeviceDpi;
        var buttonWidth = BrowserToolbarLayoutPolicy.ButtonWidth(dpi);
        var buttonGap = BrowserToolbarLayoutPolicy.ButtonGap(dpi);
        var edgePadding = BrowserToolbarLayoutPolicy.EdgePadding(dpi);
        var buttonHeight = BrowserTheme.Metrics.Scale(BrowserTheme.Metrics.InputHeight, dpi);
        var top = Math.Max(0, (ClientSize.Height - buttonHeight) / 2);

        var stripWidth = BrowserToolbarLayoutPolicy.TabStripWidth(ClientSize.Width, dpi);
        TabStrip.SetBounds(edgePadding, 0, stripWidth, ClientSize.Height);
        var x = edgePadding + stripWidth + buttonGap;
        foreach (var button in new[] { newTabButton, overviewButton, menuButton })
        {
            button.SetBounds(x, top, buttonWidth, buttonHeight);
            x += buttonWidth + buttonGap;
        }
        LayoutActiveTab();
    }

    private void LayoutActiveTab()
    {
        var bounds = TabStrip.ActiveBounds;
        var visible = bounds.IntersectsWith(TabStrip.ClientRectangle);
        var hovered = visible && bounds.Contains(TabStrip.PointToClient(MousePosition));
        var showActions = hovered || reloadStopButton.Focused || bookmarkButton.Focused || closeTabButton.Focused;
        backButton.Visible = forwardButton.Visible = addressPanel.Visible = visible;
        reloadStopButton.Visible = bookmarkButton.Visible = closeTabButton.Visible = visible && showActions;
        if (!visible)
            return;

        var dpi = DeviceDpi;
        var buttonWidth = BrowserTheme.Metrics.Scale(22, dpi);
        var inset = BrowserTheme.Metrics.Scale(6, dpi);
        var height = bounds.Height - BrowserTheme.Metrics.Scale(6, dpi);
        var top = bounds.Top + (bounds.Height - height) / 2;
        backButton.SetBounds(bounds.Left + inset, top, buttonWidth, height);
        forwardButton.SetBounds(backButton.Right, top, buttonWidth, height);
        var right = bounds.Right - inset;
        if (showActions)
        {
            closeTabButton.SetBounds(right - buttonWidth, top, buttonWidth, height);
            bookmarkButton.SetBounds(closeTabButton.Left - buttonWidth, top, buttonWidth, height);
            reloadStopButton.SetBounds(bookmarkButton.Left - buttonWidth, top, buttonWidth, height);
            right = reloadStopButton.Left;
        }
        var left = bounds.Left + BrowserTheme.Metrics.Scale(74, dpi);
        addressPanel.SetBounds(left, top, Math.Max(0, right - left), height);
    }

    private void UpdateOverviewButton()
    {
        overviewButton.RestingBackground = isOverviewActive ? theme.ControlPressed : null;
        overviewButton.EnabledForeground = isOverviewActive ? theme.Accent : null;
    }

    private void UpdateBookmarkButton()
    {
        bookmarkButton.Text = (isBookmarked
            ? BrowserGlyphs.BookmarkStarFilled
            : BrowserGlyphs.BookmarkStar).ToString();
        bookmarkButton.EnabledForeground = isBookmarked ? theme.Accent : null;
        var label = BrowserStrings.Get(isBookmarked ? "toolbar.tooltip.removeBookmark" : "toolbar.tooltip.bookmark");
        bookmarkButton.AccessibleName = label;
        toolTip.SetToolTip(bookmarkButton, label);
    }

    private BrowserThemedButton CreateGlyphButton(char glyph, string tooltipKey)
    {
        var button = new BrowserThemedButton
        {
            Text = glyph.ToString(),
            AccessibleName = BrowserStrings.Get(tooltipKey),
        };
        toolTip.SetToolTip(button, BrowserStrings.Get(tooltipKey));
        return button;
    }

    private static Font GetGlyphFont(int dpi)
    {
        return BrowserThemeManager.Instance.GetFont(
            GlyphFontFamily.Value,
            BrowserGlyphs.GlyphPointSize,
            dpi);
    }

    /// <summary>
    /// First installed family from the theme's glyph stack. On Win10 19041
    /// Segoe Fluent Icons is absent, so this lands on Segoe MDL2 Assets —
    /// which is why BrowserGlyphs restricts itself to MDL2 codepoints. A
    /// GDI Font constructor would silently substitute a text face for a
    /// missing family (tofu), hence the explicit installed-font probe.
    /// </summary>
    private static readonly Lazy<string> GlyphFontFamily = new(() =>
    {
        using var installedFonts = new InstalledFontCollection();
        var installed = installedFonts.Families
            .Select(family => family.Name)
            .ToHashSet(StringComparer.OrdinalIgnoreCase);
        foreach (var family in BrowserTheme.GlyphFontFamilies)
        {
            if (installed.Contains(family))
            {
                return family;
            }
        }

        // No icon font at all (non-Windows dev host): glyphs degrade to
        // visible placeholder boxes in the UI font instead of crashing.
        return BrowserTheme.UiFontFamily;
    });

    private void OnAddressKeyDown(object? sender, KeyEventArgs args)
    {
        if (args.KeyCode != Keys.Enter)
        {
            return;
        }

        args.Handled = true;
        args.SuppressKeyPress = true;
        SubmitAddress();
    }

    private void SubmitAddress()
    {
        AddressRequested?.Invoke(this, new BrowserAddressRequestedEventArgs(addressBox.Text));
    }
}

internal sealed class BrowserAddressRequestedEventArgs : EventArgs
{
    public BrowserAddressRequestedEventArgs(string address)
    {
        Address = address;
    }

    public string Address { get; }
}

/// <summary>
/// Fully owner-drawn flat button: system-styled buttons cannot follow the
/// shared palette (they always render light), so normal/hover/pressed and
/// disabled states are painted here from the theme instead.
/// </summary>
internal sealed class BrowserThemedButton : Button
{
    private BrowserTheme theme = BrowserTheme.Light;
    private bool isHovered;
    private bool isPressed;
    private Color? restingBackground;
    private Color? enabledForeground;

    public BrowserThemedButton()
    {
        FlatStyle = FlatStyle.Flat;
        FlatAppearance.BorderSize = 0;
        SetStyle(ControlStyles.OptimizedDoubleBuffer | ControlStyles.AllPaintingInWmPaint, true);
    }

    /// <summary>
    /// Resting-surface override for buttons that sit on a non-bar surface,
    /// e.g. the bookmark star inside the address input.
    /// </summary>
    public Color? RestingBackground
    {
        get => restingBackground;
        set
        {
            restingBackground = value;
            Invalidate();
        }
    }

    /// <summary>
    /// Enabled-text override, e.g. the accent-filled bookmark star; null
    /// falls back to the theme bar foreground.
    /// </summary>
    public Color? EnabledForeground
    {
        get => enabledForeground;
        set
        {
            enabledForeground = value;
            Invalidate();
        }
    }

    public void ApplyTheme(BrowserTheme theme)
    {
        this.theme = theme;
        BackColor = theme.BarBackground;
        ForeColor = theme.BarForeground;
        Invalidate();
    }

    protected override void OnMouseEnter(EventArgs args)
    {
        isHovered = true;
        base.OnMouseEnter(args);
        Invalidate();
    }

    protected override void OnMouseLeave(EventArgs args)
    {
        isHovered = false;
        isPressed = false;
        base.OnMouseLeave(args);
        Invalidate();
    }

    protected override void OnMouseDown(MouseEventArgs args)
    {
        if (args.Button == MouseButtons.Left)
        {
            isPressed = true;
        }

        base.OnMouseDown(args);
        Invalidate();
    }

    protected override void OnMouseUp(MouseEventArgs args)
    {
        isPressed = false;
        base.OnMouseUp(args);
        Invalidate();
    }

    protected override void OnPaint(PaintEventArgs args)
    {
        var restingColor = restingBackground ?? theme.BarBackground;
        var background = !Enabled
            ? restingColor
            : isPressed
                ? theme.ControlPressed
                : isHovered
                    ? theme.ControlHover
                    : restingColor;
        args.Graphics.Clear(background);

        var textColor = Enabled
            ? enabledForeground ?? theme.BarForeground
            : theme.DisabledForeground;
        TextRenderer.DrawText(
            args.Graphics,
            Text,
            Font,
            ClientRectangle,
            textColor,
            TextFormatFlags.HorizontalCenter
            | TextFormatFlags.VerticalCenter
            | TextFormatFlags.EndEllipsis
            | TextFormatFlags.NoPrefix);

        if (Focused && ShowFocusCues)
        {
            var focusBounds = ClientRectangle;
            focusBounds.Inflate(-2, -2);
            ControlPaint.DrawFocusRectangle(args.Graphics, focusBounds, textColor, background);
        }
    }
}

/// <summary>
/// One-pixel theme-painted border around a borderless TextBox: the system
/// FixedSingle border cannot follow the palette, this panel can. The border
/// switches to the accent while the inner box has focus. An optional
/// trailing control (the toolbar's bookmark star) docks inside the right
/// edge and the text area shrinks around it.
/// </summary>
internal sealed class BrowserThemedBorderPanel : Panel
{
    private readonly TextBox innerBox;
    private readonly Control? trailingControl;
    private readonly bool drawBorder;
    private BrowserTheme theme = BrowserTheme.Light;

    public BrowserThemedBorderPanel(TextBox innerBox, Control? trailingControl = null, bool drawBorder = true)
    {
        this.innerBox = innerBox;
        this.trailingControl = trailingControl;
        this.drawBorder = drawBorder;
        SetStyle(ControlStyles.OptimizedDoubleBuffer | ControlStyles.AllPaintingInWmPaint, true);
        Controls.Add(innerBox);
        if (trailingControl is not null)
        {
            Controls.Add(trailingControl);
        }

        innerBox.GotFocus += (_, _) => Invalidate();
        innerBox.LostFocus += (_, _) => Invalidate();
        Resize += (_, _) => LayoutInnerBox();
        LayoutInnerBox();
    }

    public void ApplyTheme(BrowserTheme theme)
    {
        this.theme = theme;
        BackColor = drawBorder ? theme.InputBackground : theme.TabActiveBackground;
        innerBox.BackColor = BackColor;
        innerBox.ForeColor = theme.InputForeground;
        LayoutInnerBox();
        Invalidate();
    }

    protected override void OnPaint(PaintEventArgs args)
    {
        base.OnPaint(args);
        if (!drawBorder)
            return;

        var borderColor = innerBox.Focused ? theme.Accent : theme.Border;
        var thickness = BrowserTheme.Metrics.Scale(BrowserTheme.Metrics.BorderThickness, DeviceDpi);
        using var pen = new Pen(borderColor, thickness);
        var inset = thickness / 2f;
        args.Graphics.DrawRectangle(
            pen,
            inset,
            inset,
            Width - thickness,
            Height - thickness);
    }

    private void LayoutInnerBox()
    {
        var horizontalPadding = BrowserTheme.Metrics.Scale(8, DeviceDpi);
        var trailingWidth = 0;
        if (trailingControl is not null)
        {
            var borderThickness = BrowserTheme.Metrics.Scale(BrowserTheme.Metrics.BorderThickness, DeviceDpi);
            var side = Math.Max(0, Height - (borderThickness * 2));
            trailingControl.SetBounds(
                Math.Max(0, Width - borderThickness - side),
                borderThickness,
                side,
                side);
            trailingWidth = side;
        }

        innerBox.Location = new Point(
            horizontalPadding,
            Math.Max(0, (Height - innerBox.PreferredHeight) / 2));
        innerBox.Width = Math.Max(0, Width - (horizontalPadding * 2) - trailingWidth);
    }
}
