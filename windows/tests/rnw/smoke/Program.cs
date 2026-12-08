using System.Diagnostics;
using System.Reflection;
using System.Runtime.InteropServices;
using Actrium.Windows;

internal static class Program
{
    [STAThread]
    private static int Main(string[] arguments)
    {
        if (arguments.Length != 3)
        {
            Console.Error.WriteLine("Expected a trusted data root and two differently fingerprinted .actr packages.");
            return 2;
        }
        Application.SetHighDpiMode(HighDpiMode.PerMonitorV2);
        using var parent = new Form { Text = "ACTR Helper smoke", Width = 900, Height = 470 };
        var layout = new TableLayoutPanel { Dock = DockStyle.Fill, ColumnCount = 3, RowCount = 1 };
        for (var index = 0; index < layout.ColumnCount; index++)
            layout.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 100f / layout.ColumnCount));
        parent.Controls.Add(layout);
        var opened = new List<ActrTabSession>();
        var result = 1;
        parent.Shown += async (_, _) =>
        {
            try
            {
                await VerifyGroupsAsync(arguments, layout, opened);
                result = 0;
            }
            catch (Exception error)
            {
                Console.Error.WriteLine(error);
            }
            finally
            {
                foreach (var session in opened)
                    session.Dispose();
                await Task.Delay(750);
                parent.Close();
            }
        };
        Application.Run(parent);
        return result;
    }

    private static async Task VerifyGroupsAsync(string[] arguments, TableLayoutPanel layout, List<ActrTabSession> opened)
    {
        var x1Id = Guid.NewGuid();
        var x1 = await OpenAsync(arguments[0], arguments[1], layout, 0, x1Id, 1, opened);
        var x2 = await OpenAsync(arguments[0], arguments[1], layout, 1, Guid.NewGuid(), 1, opened);
        var y = await OpenAsync(arguments[0], arguments[2], layout, 2, Guid.NewGuid(), 1, opened);
        if (x1.RendererPid != x2.RendererPid || x1.RendererPid == y.RendererPid)
            throw new InvalidOperationException("Unexpected Helper process grouping.");
        Console.WriteLine($"X1 and X2 share Helper PID {x1.RendererPid}. Y1 uses {y.RendererPid}.");
        await VerifySurfaceRecreationAsync(y);

        var oldPid = x1.RendererPid!.Value;
        using (var helper = Process.GetProcessById(oldPid))
            helper.Kill();
        await Task.WhenAll(x1.RendererStopped!, x2.RendererStopped!).WaitAsync(TimeSpan.FromSeconds(5));
        if (y.RendererStopped!.IsCompleted)
            throw new InvalidOperationException("The unrelated Helper stopped.");
        x1.Dispose();
        x2.Dispose();

        var recovered = await OpenAsync(arguments[0], arguments[1], layout, 0, x1Id, 2, opened);
        if (recovered.RendererPid == oldPid || recovered.RendererPid == y.RendererPid)
            throw new InvalidOperationException("The ACTR tab did not start a new Helper for its generation.");
        Console.WriteLine($"X1 rendered at generation 2 in Helper PID {recovered.RendererPid}. Y1 remained running.");
    }

    private static async Task VerifySurfaceRecreationAsync(ActrTabSession session)
    {
        var anchor = session.Presentation.Content;
        var original = anchor.Handle;
        var recreate = typeof(Control).GetMethod("RecreateHandle", BindingFlags.Instance | BindingFlags.NonPublic)
            ?? throw new InvalidOperationException("WinForms does not expose handle recreation to the probe.");
        recreate.Invoke(anchor, null);
        var replacement = anchor.Handle;
        if (replacement == original)
            throw new InvalidOperationException("WinForms retained the original parent HWND.");
        for (var attempt = 0; attempt < 60; attempt++)
        {
            if (session.RendererStopped is { IsCompleted: true } stopped)
                throw new InvalidOperationException((await stopped).Reason);
            var child = FindWindowExW(replacement, IntPtr.Zero, "Actrium.Rnw.View", null);
            if (child != IntPtr.Zero && GetWindowThreadProcessId(child, out var owner) != 0 && owner == session.RendererPid)
            {
                Console.WriteLine("Y1 received a new child HWND after WinForms recreated its parent.");
                return;
            }
            await Task.Delay(100);
        }
        throw new InvalidOperationException("The RNW Helper did not reattach to the replacement parent HWND.");
    }

    [DllImport("user32", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern IntPtr FindWindowExW(IntPtr parent, IntPtr previous, string? className, string? window);

    [DllImport("user32")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);

    private static async Task<ActrTabSession> OpenAsync(string root, string source, TableLayoutPanel layout,
        int column, Guid id, long generation, List<ActrTabSession> opened)
    {
        var package = await new ActrPackageLoader(root).OpenLocalAsync(source);
        var presentation = new ActrChildWindowPresentation();
        layout.Controls.Add(presentation.Content, column, 0);
        var session = new ActrTabSession(presentation, package, new Uri(Path.GetFullPath(source)).AbsoluteUri);
        opened.Add(session);
        await session.StartAsync(id, generation, root, CancellationToken.None);
        return session;
    }
}
