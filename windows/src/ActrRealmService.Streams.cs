#if ACTRIUM_CORE_BINDINGS && ACTRIUM_RUNTIME_BINDINGS
using System.Threading.Channels;
using uniffi.actr;

namespace Actrium.Windows;

internal sealed partial class ActrRealmService
{
    private readonly SemaphoreSlim streamGate = new(1, 1);
    private readonly SemaphoreSlim uploadSlots = new(8, 8);
    private readonly Dictionary<string, ReplyStream> replyStreams = new(StringComparer.Ordinal);

    public async Task<ChannelReader<DataChunk>> RegisterReplyStreamAsync(string streamId, CancellationToken cancellation = default)
    {
        plan.ValidateReplyStream(streamId);
        using var linked = LinkOperation(cancellation);
        await streamGate.WaitAsync(linked.Token).ConfigureAwait(false);
        try
        {
            linked.Token.ThrowIfCancellationRequested();
            if (replyStreams.Count >= 64 || replyStreams.ContainsKey(streamId))
                throw new InvalidDataException("The tab cannot register another Service reply stream with this ID.");
            var stream = new ReplyStream(target);
            replyStreams.Add(streamId, stream);
            var registered = false;
            try
            {
                await reference.RegisterServiceStream(streamId, target, stream).ConfigureAwait(false);
                registered = true;
                if (linked.IsCancellationRequested && !lifetime.IsCancellationRequested)
                {
                    await reference.UnregisterServiceStream(streamId).ConfigureAwait(false);
                    registered = false;
                }
                linked.Token.ThrowIfCancellationRequested();
                return stream.Reader;
            }
            catch
            {
                stream.Complete();
                if (!registered)
                    replyStreams.Remove(streamId);
                throw;
            }
        }
        finally
        {
            streamGate.Release();
        }
    }

    public async Task UnregisterReplyStreamAsync(string streamId, CancellationToken cancellation = default)
    {
        using var linked = LinkOperation(cancellation);
        await streamGate.WaitAsync(linked.Token).ConfigureAwait(false);
        try
        {
            if (!replyStreams.TryGetValue(streamId, out var stream))
                return;
            stream.Complete();
            await reference.UnregisterServiceStream(streamId).ConfigureAwait(false);
            replyStreams.Remove(streamId);
        }
        finally
        {
            streamGate.Release();
        }
    }

    public async Task<ActrRealmUpload> OpenUploadAsync(string route, byte[] payload, long timeoutMs, CancellationToken cancellation = default)
    {
        if (!plan.UploadsAllowed)
            throw new InvalidDataException("The verified Front does not declare Service uploads.");
        using var linked = LinkOperation(cancellation);
        if (!uploadSlots.Wait(0, linked.Token))
            throw new InvalidDataException("The tab has too many active Service uploads.");
        try
        {
            var reply = await CallAsync(route, payload, timeoutMs, linked.Token).ConfigureAwait(false);
            return new ActrRealmUpload(this, reply, LinkOperation(CancellationToken.None), uploadSlots);
        }
        catch
        {
            uploadSlots.Release();
            throw;
        }
    }

    internal async Task SendUploadAsync(string streamId, long length, bool referenced, int chunkBytes, long timeoutMs,
        Func<long, int, CancellationToken, Task<byte[]>> read, CancellationToken cancellation)
    {
        plan.ValidateUpload(streamId, length, chunkBytes, timeoutMs, referenced);
        using var linked = LinkOperation(cancellation);
        linked.CancelAfter(TimeSpan.FromMilliseconds(timeoutMs));
        ulong sequence = 1;
        for (long offset = 0; offset < length; offset += chunkBytes, sequence++)
        {
            linked.Token.ThrowIfCancellationRequested();
            var bytes = await read(offset, (int)Math.Min(chunkBytes, length - offset), linked.Token).ConfigureAwait(false);
            linked.Token.ThrowIfCancellationRequested();
            var chunk = new DataChunk(streamId, sequence, bytes, [], DateTimeOffset.UtcNow.ToUnixTimeMilliseconds());
            await reference.SendDataChunk(target, chunk, PayloadType.StreamReliable).WaitAsync(linked.Token).ConfigureAwait(false);
        }
        linked.Token.ThrowIfCancellationRequested();
    }

    private async Task CompleteReplyStreamsAsync()
    {
        await streamGate.WaitAsync().ConfigureAwait(false);
        try
        {
            foreach (var stream in replyStreams.Values)
                stream.Complete();
            replyStreams.Clear();
        }
        finally
        {
            streamGate.Release();
        }
    }

    private sealed class ReplyStream(ActrId peer) : ServiceReplyStreamCallback
    {
        private readonly Channel<DataChunk> chunks = Channel.CreateBounded<DataChunk>(new BoundedChannelOptions(32)
        {
            SingleReader = true,
            FullMode = BoundedChannelFullMode.Wait,
        });

        public ChannelReader<DataChunk> Reader => chunks.Reader;

        public Task OnStream(DataChunk chunk, ActrId sender)
        {
            if (sender == peer && (chunk.Payload.Length > 1_048_576 || !chunks.Writer.TryWrite(chunk)))
                chunks.Writer.TryComplete(new InvalidDataException("The Service reply stream exceeded the local receive limit."));
            return Task.CompletedTask;
        }

        public Task OnHistoryFull()
        {
            chunks.Writer.TryComplete(new InvalidDataException("The Service reply stream has too many missing chunks."));
            return Task.CompletedTask;
        }

        public void Complete() => chunks.Writer.TryComplete();
    }
}

internal interface IActrRealmUpload : IDisposable
{
    ReadOnlyMemory<byte> InitialReply { get; }
    Task SendAsync(string streamId, byte[] payload, int chunkBytes, long timeoutMs, CancellationToken cancellation);
    Task SendAsync(string streamId, ActrFileReferences.Lease file, int chunkBytes, long timeoutMs, CancellationToken cancellation);
    Task<byte[]> CallAsync(string route, byte[] payload, long timeoutMs, CancellationToken cancellation);
}

internal sealed class ActrRealmUpload : IActrRealmUpload
{
    private readonly ActrRealmService service;
    private readonly CancellationTokenSource lifetime;
    private readonly object gate = new();
    private bool busy;
    private bool closed;
    private bool submitted;

    public ActrRealmUpload(ActrRealmService service, byte[] reply, CancellationTokenSource lifetime, SemaphoreSlim slots)
    {
        this.service = service;
        this.lifetime = lifetime;
        InitialReply = reply;
        lifetime.Token.Register(static state => ((SemaphoreSlim)state!).Release(), slots);
        lifetime.CancelAfter(TimeSpan.FromMinutes(5));
    }

    public ReadOnlyMemory<byte> InitialReply { get; }

    public Task SendAsync(string streamId, byte[] payload, int chunkBytes, long timeoutMs, CancellationToken cancellation) =>
        SendAsync(streamId, payload.LongLength, false, chunkBytes, timeoutMs,
            (offset, count, _) => Task.FromResult(payload.AsSpan((int)offset, count).ToArray()), cancellation);

    public Task SendAsync(string streamId, ActrFileReferences.Lease file, int chunkBytes, long timeoutMs, CancellationToken cancellation) =>
        SendAsync(streamId, file.Size, true, chunkBytes, timeoutMs, file.ReadAsync, cancellation);

    private async Task SendAsync(string streamId, long length, bool referenced, int chunkBytes, long timeoutMs,
        Func<long, int, CancellationToken, Task<byte[]>> read, CancellationToken cancellation)
    {
        using var call = Begin(cancellation, sending: true);
        try
        {
            await service.SendUploadAsync(streamId, length, referenced, chunkBytes, timeoutMs, read, call.Token)
                .ConfigureAwait(false);
        }
        finally
        {
            Release();
        }
    }

    public async Task<byte[]> CallAsync(string route, byte[] payload, long timeoutMs, CancellationToken cancellation = default)
    {
        using var call = Begin(cancellation);
        try
        {
            return await service.CallAsync(route, payload, timeoutMs, call.Token).ConfigureAwait(false);
        }
        finally
        {
            Release();
        }
    }

    private CancellationTokenSource Begin(CancellationToken cancellation, bool sending = false)
    {
        lock (gate)
        {
            ObjectDisposedException.ThrowIf(closed, this);
            lifetime.Token.ThrowIfCancellationRequested();
            if (busy)
                throw new InvalidOperationException("The Service upload already has a pending operation.");
            if (sending && submitted)
                throw new InvalidOperationException("A file send was already attempted. Start a new Service upload.");
            var linked = CancellationTokenSource.CreateLinkedTokenSource(lifetime.Token, cancellation);
            busy = true;
            submitted |= sending;
            return linked;
        }
    }

    private void Release()
    {
        lock (gate)
        {
            busy = false;
        }
    }

    public void Dispose()
    {
        lock (gate)
        {
            if (closed)
                return;
            closed = true;
            lifetime.Cancel();
            lifetime.Dispose();
        }
    }
}
#endif
