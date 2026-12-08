using System.Drawing;
using System.Windows.Forms;
using Microsoft.Web.WebView2.Core;

namespace Actrium.Windows;

internal sealed class BrowserScriptDialogManager(Form owner)
{
    private bool dialogOpen;

    public void Handle(CoreWebView2ScriptDialogOpeningEventArgs args, Func<bool> canPresent)
    {
        if (dialogOpen || owner.IsDisposed || !owner.IsHandleCreated || !canPresent())
            return;

        // A native modal must start after the WebView2 callback has returned.
        var deferral = args.GetDeferral();
        owner.BeginInvoke(() =>
        {
            try
            {
                if (!dialogOpen && !owner.IsDisposed && canPresent())
                    Show(args, canPresent);
            }
            finally
            {
                deferral.Complete();
            }
        });
    }

    private void Show(CoreWebView2ScriptDialogOpeningEventArgs args, Func<bool> canPresent)
    {
        dialogOpen = true;
        try
        {
            var title = BrowserScriptDialogPolicy.GetTitle(args.Uri);
            if (args.Kind == CoreWebView2ScriptDialogKind.Prompt)
            {
                var value = ShowPrompt(title, args.Message, args.DefaultText);
                if (value is not null && canPresent())
                {
                    args.ResultText = value;
                    args.Accept();
                }
                return;
            }

            var accepted = args.Kind switch
            {
                CoreWebView2ScriptDialogKind.Alert => MessageBox.Show(owner, args.Message, title,
                    MessageBoxButtons.OK, MessageBoxIcon.Information) == DialogResult.OK,
                CoreWebView2ScriptDialogKind.Confirm => MessageBox.Show(owner, args.Message, title,
                    MessageBoxButtons.OKCancel, MessageBoxIcon.Question) == DialogResult.OK,
                CoreWebView2ScriptDialogKind.Beforeunload => MessageBox.Show(owner, BrowserStrings.Get("dialog.script.leave"), title,
                    MessageBoxButtons.YesNo, MessageBoxIcon.Question, MessageBoxDefaultButton.Button2) == DialogResult.Yes,
                _ => false,
            };
            if (accepted && canPresent())
                args.Accept();
        }
        finally
        {
            dialogOpen = false;
        }
    }

    private string? ShowPrompt(string title, string message, string defaultText)
    {
        using var dialog = new Form
        {
            Text = title,
            ClientSize = new Size(420, 166),
            AutoScaleMode = AutoScaleMode.Dpi,
            FormBorderStyle = FormBorderStyle.FixedDialog,
            StartPosition = FormStartPosition.CenterParent,
            MaximizeBox = false,
            MinimizeBox = false,
            ShowInTaskbar = false,
        };
        var layout = new TableLayoutPanel { Dock = DockStyle.Fill, Padding = new Padding(12), RowCount = 3, ColumnCount = 1 };
        layout.RowStyles.Add(new RowStyle(SizeType.Percent, 100));
        layout.RowStyles.Add(new RowStyle(SizeType.AutoSize));
        layout.RowStyles.Add(new RowStyle(SizeType.Absolute, 36));
        var explanation = new TextBox
        {
            Text = message, Multiline = true, ReadOnly = true, BorderStyle = BorderStyle.None,
            ScrollBars = ScrollBars.Vertical, Dock = DockStyle.Fill, TabStop = false,
            BackColor = SystemColors.Control,
        };
        var input = new TextBox { Text = defaultText, Dock = DockStyle.Top };
        var buttons = new FlowLayoutPanel
        {
            Dock = DockStyle.Fill, FlowDirection = FlowDirection.RightToLeft, WrapContents = false,
        };
        var accept = new Button { Text = BrowserStrings.Get("dialog.script.ok"), DialogResult = DialogResult.OK };
        var cancel = new Button { Text = BrowserStrings.Get("dialog.script.cancel"), DialogResult = DialogResult.Cancel };
        buttons.Controls.Add(cancel);
        buttons.Controls.Add(accept);
        layout.Controls.Add(explanation, 0, 0);
        layout.Controls.Add(input, 0, 1);
        layout.Controls.Add(buttons, 0, 2);
        dialog.Controls.Add(layout);
        dialog.AcceptButton = accept;
        dialog.CancelButton = cancel;
        dialog.ActiveControl = input;
        return dialog.ShowDialog(owner) == DialogResult.OK ? input.Text : null;
    }
}
