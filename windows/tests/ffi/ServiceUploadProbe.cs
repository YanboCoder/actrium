#if ACTR_RUNTIME_BINDINGS
using System.Text.Json;
using Actrium.Windows;

internal static class ServiceUploadProbe
{
    public static async Task RunAsync(string root, DiscoveredRealm realm, VerifiedRealmFront front)
    {
        var upload = new RecordingUpload();
        await using var tab = new ActrTabService(root, realm, front, (route, bytes, timeout, _) =>
        {
            CoreProbe.Equal("fixture.Upload.Open", route);
            CoreProbe.Equal("AQ==", Convert.ToBase64String(bytes));
            CoreProbe.Equal(1000L, timeout);
            return Task.FromResult<IActrRealmUpload>(upload);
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

    private static async Task<JsonElement> SendAsync(ActrTabService tab, object payload)
    {
        var request = JsonSerializer.SerializeToElement(new { method = "service.upload", payload });
        return JsonSerializer.SerializeToElement(await tab.ReceiveAsync(request, CancellationToken.None));
    }

    private sealed class RecordingUpload : IActrRealmUpload
    {
        public ReadOnlyMemory<byte> InitialReply => new byte[] { 2 };
        public int Sends { get; private set; }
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

        public Task<byte[]> CallAsync(string route, byte[] payload, long timeoutMs, CancellationToken cancellation) =>
            throw new InvalidOperationException("The probe did not request an upload RPC.");

        public void Dispose() => Closed = true;
    }
}
#endif
