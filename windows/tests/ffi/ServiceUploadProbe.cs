#if ACTR_RUNTIME_BINDINGS
using System.Text.Json;
using Actrium.Windows;

internal static class ServiceUploadProbe
{
    public static async Task RunAsync(string root, DiscoveredRealm realm, VerifiedRealmFront front)
    {
        var upload = new RecordingUpload();
        var referenceUpload = new RecordingUpload();
        var interruptedUpload = new RecordingUpload(holdReference: true);
        await using var tab = new ActrTabService(root, realm, front, (route, bytes, timeout, _) =>
        {
            CoreProbe.Equal("AQ==", Convert.ToBase64String(bytes));
            CoreProbe.Equal(1000L, timeout);
            return Task.FromResult<IActrRealmUpload>(route switch
            {
                "fixture.Upload.Open" => upload,
                "fixture.Upload.OpenReference" => referenceUpload,
                "fixture.Upload.OpenInterrupted" => interruptedUpload,
                _ => throw new InvalidOperationException($"Unexpected fixture upload route {route}."),
            });
        });

        var opened = await SendAsync(tab, new
        {
            action = "open", route = "fixture.Upload.Open", payloadBase64 = "AQ==", timeoutMs = 1000,
        });
        var uploadId = opened.GetProperty("uploadId").GetString();
        CoreProbe.Equal(true, Guid.TryParseExact(uploadId, "D", out _));
        CoreProbe.Equal("Ag==", opened.GetProperty("payloadBase64").GetString());

        var send = new { action = "send", uploadId, streamId = "fixture", chunkSize = 1, payloadBase64 = "Aw==", timeoutMs = 1000 };
        await SendAsync(tab, send);
        CoreProbe.Equal(1, upload.Sends);
        await VerifyReferenceAsync(tab, root, referenceUpload, interruptedUpload);
        await SendAsync(tab, new { action = "close", uploadId, timeoutMs = 1000 });
        CoreProbe.Equal(true, upload.Closed);
        try
        {
            await SendAsync(tab, send);
        }
        catch (InvalidOperationException error) when (error.Message == "The Service upload is no longer active.")
        {
            Console.WriteLine("[ok] Windows upload returns a canonical UUID and supports open, send, and close");
            return;
        }
        throw new InvalidOperationException("A closed Service upload still accepted a send.");
    }

    private static async Task VerifyReferenceAsync(ActrTabService tab, string root, RecordingUpload upload,
        RecordingUpload interrupted)
    {
        var path = Path.Combine(root, "upload-reference.txt");
        await using (var file = File.Create(path))
        {
            file.SetLength(16 * 1024 * 1024);
            file.Position = file.Length - 1;
            file.WriteByte(42);
        }
        using var references = new ActrFileReferences();
        using var unrelated = new ActrFileReferences();
        var selected = references.Select([path]).Single();
        var fileId = selected.FileId.ToString("D");
        var opened = await SendAsync(tab, new
        {
            action = "open", route = "fixture.Upload.OpenReference", payloadBase64 = "AQ==", timeoutMs = 1000,
        });
        var uploadId = opened.GetProperty("uploadId").GetString();
        var send = new { action = "send", uploadId, streamId = "fixture", chunkSize = 1, fileId, timeoutMs = 1000 };
        await RejectAsync<FileNotFoundException>(() => SendAsync(tab, send, unrelated));
        await RejectAsync<InvalidDataException>(() => SendAsync(tab,
            new { send.action, send.uploadId, send.streamId, send.chunkSize, send.fileId, send.timeoutMs, payloadBase64 = "" },
            references));
        await SendAsync(tab, send, references);
        CoreProbe.Equal(1, upload.ReferenceSends);
        references.Release(selected.FileId);
        await RejectAsync<FileNotFoundException>(() => SendAsync(tab, send, references));
        Console.WriteLine("[ok] Windows upload accepts a 16 MiB reference from its own document");

        var reopened = references.Select([path]).Single();
        var interruptedSession = await SendAsync(tab, new
        {
            action = "open", route = "fixture.Upload.OpenInterrupted", payloadBase64 = "AQ==", timeoutMs = 1000,
        });
        using var cancellation = new CancellationTokenSource();
        var sending = SendAsync(tab, new
        {
            send.action, send.streamId, send.chunkSize, send.timeoutMs,
            uploadId = interruptedSession.GetProperty("uploadId").GetString(), fileId = reopened.FileId.ToString("D"),
        }, references, cancellation.Token);
        try { await interrupted.ReferenceStarted.Task.WaitAsync(TimeSpan.FromSeconds(5)); }
        finally { cancellation.Cancel(); }
        await RejectAsync<OperationCanceledException>(() => sending);
        Console.WriteLine("[ok] Windows propagates cancellation during a referenced upload");
    }

    private static async Task RejectAsync<T>(Func<Task<JsonElement>> action) where T : Exception
    {
        try { await action(); }
        catch (T) { return; }
        throw new InvalidOperationException($"Expected {typeof(T).Name}.");
    }

    private static async Task<JsonElement> SendAsync(ActrTabService tab, object payload, ActrFileReferences? references = null,
        CancellationToken cancellation = default)
    {
        var request = JsonSerializer.SerializeToElement(new { method = "service.upload", payload });
        return JsonSerializer.SerializeToElement(await tab.ReceiveAsync(request, cancellation, references));
    }

    private sealed class RecordingUpload(bool holdReference = false) : IActrRealmUpload
    {
        public ReadOnlyMemory<byte> InitialReply => new byte[] { 2 };
        public int Sends { get; private set; }
        public int ReferenceSends { get; private set; }
        public TaskCompletionSource ReferenceStarted { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public bool Closed { get; private set; }

        public Task SendAsync(string streamId, byte[] payload, int chunkBytes, long timeoutMs, CancellationToken cancellation)
        {
            CoreProbe.Equal("fixture", streamId);
            CoreProbe.Equal("Aw==", Convert.ToBase64String(payload));
            CoreProbe.Equal(1, chunkBytes);
            CoreProbe.Equal(1000L, timeoutMs);
            Sends++;
            return Task.CompletedTask;
        }

        public async Task SendAsync(string streamId, ActrFileReferences.Lease file, int chunkBytes, long timeoutMs,
            CancellationToken cancellation)
        {
            CoreProbe.Equal("fixture", streamId);
            CoreProbe.Equal(16 * 1024 * 1024L, file.Size);
            CoreProbe.Equal((byte)42, (await file.ReadAsync(file.Size - 1, chunkBytes, cancellation)).Single());
            CoreProbe.Equal(1000L, timeoutMs);
            ReferenceSends++;
            ReferenceStarted.TrySetResult();
            if (holdReference)
                await Task.Delay(Timeout.Infinite, cancellation);
        }

        public Task<byte[]> CallAsync(string route, byte[] payload, long timeoutMs, CancellationToken cancellation) =>
            throw new InvalidOperationException("The probe did not request an upload RPC.");

        public void Dispose() => Closed = true;
    }
}
#endif
