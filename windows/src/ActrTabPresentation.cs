using System.Globalization;
using System.Runtime.InteropServices;
using System.Text.Json;

namespace Actrium.Windows;

internal interface IActrTabPresentation : IDisposable
{
    Control Content { get; }
    Task<string> Failed { get; }
    Task AttachAsync(ActrRendererView view, CancellationToken cancellation);
    void SetActive(bool active);
    void RequestFocus();
}

internal sealed class ActrChildWindowPresentation : IActrTabPresentation
{
    private readonly Panel anchor = new() { Dock = DockStyle.Fill };
    private readonly SemaphoreSlim attachment = new(1, 1);
    private readonly TaskCompletionSource<string> failure = new(TaskCreationOptions.RunContinuationsAsynchronously);
    private ActrRendererView? view;
    private IntPtr mountedParent;
    private bool active;
    private bool resizing;
    private bool resizePending;

    public ActrChildWindowPresentation()
    {
        anchor.SizeChanged += SizeChanged;
        anchor.HandleCreated += HandleChanged;
        anchor.HandleDestroyed += HandleChanged;
    }

    public Control Content => anchor;
    public Task<string> Failed => failure.Task;

    public async Task AttachAsync(ActrRendererView rendererView, CancellationToken cancellation)
    {
        _ = anchor.Handle;
        view = rendererView;
        await SynchronizeHandleAsync(cancellation);
    }

    private async Task SynchronizeHandleAsync(CancellationToken cancellation = default)
    {
        await attachment.WaitAsync(cancellation);
        try
        {
            if (view is not { } renderer)
                return;
            var handle = anchor.IsHandleCreated ? anchor.Handle : IntPtr.Zero;
            if (handle == mountedParent)
                return;
            if (mountedParent != IntPtr.Zero)
            {
                await renderer.SendAsync<object>("detach", null, cancellation);
                mountedParent = IntPtr.Zero;
            }
            if (handle == IntPtr.Zero)
                return;
            var parent = unchecked((ulong)handle.ToInt64()).ToString(CultureInfo.InvariantCulture);
            var response = await renderer.SendAsync("attach", new { parent, owner = Environment.ProcessId }, cancellation);
            mountedParent = handle;
            var child = ReadWindow(response);
            if (GetWindowThreadProcessId(child, out var owner) == 0 || owner != renderer.ProcessId || GetParent(child) != handle)
                throw new InvalidDataException("The presented ACTR window does not belong to the expected Helper.");
            await SendSizeAsync(cancellation);
            if (active)
                await renderer.SendAsync("show", new { visible = true }, cancellation);
        }
        finally
        {
            attachment.Release();
        }
    }

    private void HandleChanged(object? sender, EventArgs args)
    {
        if (view is not null)
            _ = DispatchAsync(SynchronizeHandleAsync());
    }

    public void SetActive(bool visible)
    {
        if (active == visible)
            return;
        active = visible;
        if (view is { } renderer)
            _ = DispatchAsync(renderer.SendAsync("show", new { visible }));
    }

    public void RequestFocus()
    {
        if (view is { } renderer)
            _ = DispatchAsync(renderer.SendAsync<object>("focus", null));
    }

    private async void SizeChanged(object? sender, EventArgs args)
    {
        resizePending = true;
        if (resizing || view is null)
            return;
        resizing = true;
        try
        {
            while (resizePending && view is not null)
            {
                resizePending = false;
                await SendSizeAsync();
            }
        }
        catch (Exception error) when (error is IOException or OperationCanceledException or InvalidOperationException)
        {
            if (view is not null)
                failure.TrySetResult(error.Message);
        }
        finally
        {
            resizing = false;
        }
    }

    private Task SendSizeAsync(CancellationToken cancellation = default) => view is { } renderer
        ? renderer.SendAsync("size", new { width = anchor.ClientSize.Width, height = anchor.ClientSize.Height }, cancellation)
        : Task.CompletedTask;

    private async Task DispatchAsync(Task command)
    {
        try
        {
            await command.ConfigureAwait(false);
        }
        catch (Exception error) when (error is IOException or InvalidDataException
            or OperationCanceledException or InvalidOperationException)
        {
            if (view is not null)
                failure.TrySetResult(error.Message);
        }
    }

    private static IntPtr ReadWindow(JsonElement message)
    {
        if (!ulong.TryParse(message.GetProperty("hwnd").GetString(), NumberStyles.None, CultureInfo.InvariantCulture, out var raw)
            || raw == 0)
            throw new InvalidDataException("The ACTR renderer returned an invalid HWND.");
        return new IntPtr(unchecked((long)raw));
    }

    public void Dispose()
    {
        view = null;
        anchor.SizeChanged -= SizeChanged;
        anchor.HandleCreated -= HandleChanged;
        anchor.HandleDestroyed -= HandleChanged;
        anchor.Dispose();
    }

    [DllImport("user32")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);

    [DllImport("user32")]
    private static extern IntPtr GetParent(IntPtr window);
}
