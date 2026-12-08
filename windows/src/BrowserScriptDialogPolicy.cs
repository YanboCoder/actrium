namespace Actrium.Windows;

internal static class BrowserScriptDialogPolicy
{
    public static string GetTitle(string? source)
    {
        if (!Uri.TryCreate(source, UriKind.Absolute, out var uri))
            return BrowserStrings.Get("dialog.script.webPage");
        if (uri.IsFile)
            return BrowserStrings.Get("dialog.script.localFile");
        return uri.Scheme is "http" or "https"
            ? uri.GetComponents(UriComponents.SchemeAndServer, UriFormat.UriEscaped)
            : BrowserStrings.Get("dialog.script.webPage");
    }
}
