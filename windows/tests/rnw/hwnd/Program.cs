using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

internal static class Program
{
    [STAThread]
    private static int Main(string[] arguments)
    {
        Application.SetHighDpiMode(HighDpiMode.PerMonitorV2);
        var executable = Path.GetFullPath(arguments.Single());
        using var form = new Form { Text = "RNW HWND probe", Width = 680, Height = 420, TopMost = true };
        var address = new TextBox { Dock = DockStyle.Top, PlaceholderText = "Address" };
        var dock = new Panel { Dock = DockStyle.Fill };
        form.Controls.Add(dock);
        form.Controls.Add(address);
        var result = 1;
        form.Shown += async (_, _) =>
        {
            try
            {
                await VerifyAsync(form, address, dock, executable);
                result = 0;
            }
            catch (Exception error)
            {
                Console.Error.WriteLine(error);
            }
            finally
            {
                form.Close();
            }
        };
        Application.Run(form);
        return result;
    }

    private static async Task VerifyAsync(Form form, TextBox address, Panel dock, string executable)
    {
        using var helper = Process.Start(new ProcessStartInfo(executable)
        {
            UseShellExecute = false,
            WorkingDirectory = Path.GetDirectoryName(executable)!
        }) ?? throw new InvalidOperationException("Did not start RNW.");
        try
        {
            var child = await WaitForWindowAsync(helper);
            var threadId = GetWindowThreadProcessId(child, out var processId);
            if (processId != helper.Id)
                throw new InvalidOperationException("HWND belongs to a different process.");
            const int popupCaptionAndFrame = unchecked((int)0x80C40000);
            const int childStyle = 0x40000000;
            SetWindowLong(child, -16, (GetWindowLong(child, -16) & ~popupCaptionAndFrame) | childStyle);
            Marshal.SetLastPInvokeError(0);
            if (SetParent(child, dock.Handle) == IntPtr.Zero && Marshal.GetLastPInvokeError() != 0)
                throw new Win32Exception(Marshal.GetLastPInvokeError(), "Could not embed RNW HWND.");
            if (!SetWindowPos(child, IntPtr.Zero, 0, 0, dock.Width, dock.Height, 0x0074))
                throw new Win32Exception(Marshal.GetLastPInvokeError(), "Could not size RNW HWND.");
            form.Activate();
            await Task.Delay(750);
            FocusChild(child);
            Console.WriteLine($"Focus baseline: {ElapsedMilliseconds(() => SetFocus(address.Handle))} ms");
            FocusChild(child);
            Console.WriteLine($"Focus with RNW UI paused: {MeasureWhileSuspended(threadId, () => SetFocus(address.Handle))} ms");
            FocusChild(child);
            Console.WriteLine($"Hide embedded page with RNW UI paused: {MeasureWhileSuspended(threadId, dock.Hide)} ms");
            dock.Show();
            FocusChild(child);
            Console.WriteLine($"Detach embedded page with RNW UI paused: {MeasureWhileSuspended(threadId, () => SetParent(child, IntPtr.Zero))} ms");
        }
        finally
        {
            if (!helper.HasExited)
            {
                helper.Kill();
                await helper.WaitForExitAsync();
            }
        }
    }

    private static async Task<IntPtr> WaitForWindowAsync(Process helper)
    {
        for (var attempt = 0; attempt < 100; attempt++)
        {
            if (helper.HasExited)
                throw new InvalidOperationException($"RNW exited with code 0x{helper.ExitCode:X8} before publishing an HWND.");
            helper.Refresh();
            if (helper.MainWindowHandle != IntPtr.Zero)
                return helper.MainWindowHandle;
            await Task.Delay(100);
        }
        throw new TimeoutException("RNW did not publish an HWND.");
    }

    private static void FocusChild(IntPtr child)
    {
        SetFocus(child);
        var focused = GetFocus();
        if (focused != child && !IsChild(child, focused))
            throw new InvalidOperationException("The Windows input queue did not report focus inside RNW.");
    }

    private static long MeasureWhileSuspended(uint threadId, Action action)
    {
        using var suspended = new ManualResetEventSlim();
        using var thread = OpenThread(2, false, threadId);
        if (thread.IsInvalid)
            throw new Win32Exception(Marshal.GetLastPInvokeError(), "Could not open the RNW UI thread.");
        var resume = Task.Run(() =>
        {
            if (SuspendThread(thread) == uint.MaxValue)
                throw new Win32Exception(Marshal.GetLastPInvokeError(), "Could not suspend the RNW UI thread.");
            try
            {
                suspended.Set();
                Thread.Sleep(1800);
            }
            finally
            {
                ResumeThread(thread);
            }
        });
        try
        {
            if (!suspended.Wait(1000))
                throw new TimeoutException("The RNW UI thread did not suspend.");
            return ElapsedMilliseconds(action);
        }
        finally
        {
            resume.GetAwaiter().GetResult();
        }
    }

    private static long ElapsedMilliseconds(Action action)
    {
        var timer = Stopwatch.StartNew();
        action();
        return timer.ElapsedMilliseconds;
    }

    [DllImport("user32", SetLastError = true)] private static extern IntPtr SetParent(IntPtr child, IntPtr parent);
    [DllImport("user32", EntryPoint = "GetWindowLongW")] private static extern int GetWindowLong(IntPtr window, int index);
    [DllImport("user32", EntryPoint = "SetWindowLongW")] private static extern int SetWindowLong(IntPtr window, int index, int value);
    [DllImport("user32", SetLastError = true)] private static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int w, int h, uint flags);
    [DllImport("user32")] private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32")] private static extern IntPtr SetFocus(IntPtr window);
    [DllImport("user32")] private static extern IntPtr GetFocus();
    [DllImport("user32")] private static extern bool IsChild(IntPtr parent, IntPtr child);
    [DllImport("kernel32", SetLastError = true)] private static extern SafeWaitHandle OpenThread(uint access, bool inherit, uint id);
    [DllImport("kernel32", SetLastError = true)] private static extern uint SuspendThread(SafeWaitHandle thread);
    [DllImport("kernel32", SetLastError = true)] private static extern uint ResumeThread(SafeWaitHandle thread);
}
