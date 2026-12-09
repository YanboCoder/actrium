using Windows.Foundation;
using Windows.Graphics.Imaging;
using Windows.Storage.Streams;

namespace Actrium.Windows;

internal static class ActrSelectedFileImage
{
    private const int MaximumSourceBytes = 32 * 1024 * 1024;
    private const int ThumbnailBytes = 12 * 1024;
    private const int PreviewBytes = 2 * 1024 * 1024;
    private static readonly int[] ThumbnailSizes = [128];
    private static readonly int[] PreviewSizes = [2048, 1024, 512];
    // Interlaced images can allocate a full frame in the codec before scaling.
    private static readonly SemaphoreSlim Decoders = new(2, 2);

    public static async Task<byte[]?> RenderAsync(ActrFileReferences.Lease file, bool thumbnail, CancellationToken cancellation)
    {
        if (file.Size == 0 || file.Size > MaximumSourceBytes)
            return null;
        await Decoders.WaitAsync(cancellation).ConfigureAwait(false);
        try
        {
            file.CheckUnchanged();
            var image = await DecodeAsync(file, thumbnail, cancellation).ConfigureAwait(false);
            file.CheckUnchanged();
            return image;
        }
        finally
        {
            Decoders.Release();
        }
    }

    private static async Task<byte[]?> DecodeAsync(ActrFileReferences.Lease file, bool thumbnail, CancellationToken cancellation)
    {
        using var source = file.OpenImageStream(cancellation);
        using var input = source.AsRandomAccessStream();
        try
        {
            var decoder = await BitmapDecoder.CreateAsync(input).AsTask(cancellation).ConfigureAwait(false);
            if (decoder.PixelWidth is < 1 or > 8192 || decoder.PixelHeight is < 1 or > 8192)
                return null;
            var png = !thumbnail && decoder.BitmapAlphaMode != BitmapAlphaMode.Ignore;
            var limit = thumbnail ? ThumbnailBytes : PreviewBytes;
            foreach (var pixels in thumbnail ? ThumbnailSizes : PreviewSizes)
            {
                var image = await DecodePixelsAsync(decoder, pixels, cancellation).ConfigureAwait(false);
                var encoded = await EncodeAsync(image, png, 0.85f, limit, cancellation).ConfigureAwait(false);
                if (encoded is null && !png)
                    encoded = await EncodeAsync(image, false, 0.42f, limit, cancellation).ConfigureAwait(false);
                if (encoded is not null)
                    return encoded;
            }
            return null;
        }
        catch (Exception error) when (IsUnsupportedImage(error))
        {
            return null;
        }
    }

    private static async Task<Pixels> DecodePixelsAsync(BitmapDecoder decoder, int pixels, CancellationToken cancellation)
    {
        var scale = Math.Min(1.0, pixels / (double)Math.Max(decoder.PixelWidth, decoder.PixelHeight));
        var width = Math.Max(1, (uint)Math.Round(decoder.PixelWidth * scale));
        var height = Math.Max(1, (uint)Math.Round(decoder.PixelHeight * scale));
        var transform = new BitmapTransform
        {
            ScaledWidth = width,
            ScaledHeight = height,
            InterpolationMode = BitmapInterpolationMode.Fant,
        };
        var data = await decoder.GetPixelDataAsync(BitmapPixelFormat.Bgra8, BitmapAlphaMode.Straight, transform,
            ExifOrientationMode.RespectExifOrientation, ColorManagementMode.ColorManageToSRgb)
            .AsTask(cancellation).ConfigureAwait(false);
        var rotated = decoder.OrientedPixelWidth != decoder.PixelWidth;
        return new Pixels(data.DetachPixelData(), rotated ? height : width, rotated ? width : height);
    }

    private static async Task<byte[]?> EncodeAsync(Pixels image, bool png, float quality, int limit, CancellationToken cancellation)
    {
        using var output = new InMemoryRandomAccessStream();
        var encoder = png
            ? await BitmapEncoder.CreateAsync(BitmapEncoder.PngEncoderId, output).AsTask(cancellation).ConfigureAwait(false)
            : await BitmapEncoder.CreateAsync(BitmapEncoder.JpegEncoderId, output,
                new BitmapPropertySet { ["ImageQuality"] = new BitmapTypedValue(quality, PropertyType.Single) })
                .AsTask(cancellation).ConfigureAwait(false);
        encoder.SetPixelData(BitmapPixelFormat.Bgra8, png ? BitmapAlphaMode.Straight : BitmapAlphaMode.Ignore,
            image.Width, image.Height, 96, 96, image.Data);
        await encoder.FlushAsync().AsTask(cancellation).ConfigureAwait(false);
        if (output.Size > (ulong)limit)
            return null;
        using var stream = output.AsStreamForRead();
        stream.Position = 0;
        var bytes = new byte[(int)output.Size];
        await stream.ReadExactlyAsync(bytes, cancellation).ConfigureAwait(false);
        return bytes;
    }

    // WIC reports unknown formats, missing codecs and malformed images separately from I/O failures.
    private static bool IsUnsupportedImage(Exception error) => unchecked((uint)error.HResult) is
        0x88982F07 or 0x88982F0B or 0x88982F50 or 0x88982F60 or 0x88982F61 or 0x88982F62 or 0x88982F63 or 0x88982F72;

    private sealed record Pixels(byte[] Data, uint Width, uint Height);
}
