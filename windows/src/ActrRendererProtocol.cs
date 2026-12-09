using System.Buffers.Binary;
using System.Text.Encodings.Web;
using System.Text.Json;

namespace Actrium.Windows;

internal sealed record ActrRendererReply(object? Value, IDisposable Lifetime) : IDisposable
{
    public void Dispose() => Lifetime.Dispose();
}

internal static class ActrRendererProtocol
{
    public const int MaximumMessageBytes = 128 * 1024 * 1024;
    public const int MaximumRendererReplyBytes = 12 * 1024 * 1024;

    private static readonly JsonSerializerOptions Json = new(JsonSerializerDefaults.Web)
    {
        Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
    };

    public static async Task WriteAsync<T>(Stream stream, T message, CancellationToken cancellation = default)
    {
        var data = JsonSerializer.SerializeToUtf8Bytes(message, Json);
        ValidateLength(data.Length, MaximumMessageBytes);
        var length = new byte[sizeof(int)];
        BinaryPrimitives.WriteInt32LittleEndian(length, data.Length);
        await stream.WriteAsync(length, cancellation).ConfigureAwait(false);
        await stream.WriteAsync(data, cancellation).ConfigureAwait(false);
        await stream.FlushAsync(cancellation).ConfigureAwait(false);
    }

    public static async Task<JsonDocument?> ReadAsync(Stream stream, CancellationToken cancellation = default,
        int maximumBytes = MaximumMessageBytes)
    {
        var header = new byte[sizeof(int)];
        if (await stream.ReadAsync(header.AsMemory(0, 1), cancellation).ConfigureAwait(false) == 0)
            return null;
        await stream.ReadExactlyAsync(header.AsMemory(1), cancellation).ConfigureAwait(false);
        var length = BinaryPrimitives.ReadInt32LittleEndian(header);
        ValidateLength(length, maximumBytes);
        var payload = new byte[length];
        await stream.ReadExactlyAsync(payload, cancellation).ConfigureAwait(false);
        return JsonDocument.Parse(payload);
    }

    private static void ValidateLength(int length, int maximumBytes)
    {
        if (length <= 0 || length > maximumBytes)
            throw new InvalidDataException("The ACTR renderer message has an invalid length.");
    }
}
