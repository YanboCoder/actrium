using Actrium.Windows;

internal static class SelectedFileImageProbe
{
    public static async Task RunAsync(string root)
    {
        var path = Path.Combine(root, "transparent.png");
        await File.WriteAllBytesAsync(path, Convert.FromBase64String(
            "iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAYAAAD0In+KAAAAEUlEQVR4nGP4z8DQwPCf4T8ADn0Dfur2k8AAAAAASUVORK5CYII="));
        var textPath = Path.Combine(root, "non-image.txt");
        await File.WriteAllTextAsync(textPath, "This is a text file.");
        using var references = new ActrFileReferences();
        var files = references.Select([path, textPath]);
        using var image = references.Acquire(files[0].FileId);
        var thumbnail = await ActrSelectedFileImage.RenderAsync(image, thumbnail: true, CancellationToken.None);
        CoreProbe.Equal(true, thumbnail is { Length: <= 12 * 1024 } && thumbnail[0] == 0xff && thumbnail[1] == 0xd8);
        var preview = await ActrSelectedFileImage.RenderAsync(image, thumbnail: false, CancellationToken.None);
        CoreProbe.Equal(true, preview is { Length: <= 2 * 1024 * 1024 } && preview.AsSpan(1, 3).SequenceEqual("PNG"u8));
        using var text = references.Acquire(files[1].FileId);
        CoreProbe.Equal<byte[]?>(null, await ActrSelectedFileImage.RenderAsync(text, thumbnail: true, CancellationToken.None));
        Console.WriteLine("[ok] Windows creates bounded JPEG thumbnails and PNG previews from selected files");
    }
}
