namespace Actrium.Windows;

internal static class NavigationPolicy
{
    public const string HomeAddress = "about:blank";
    private const string LegacyHomeAddress = "actro://home";
    public const string HistoryAddress = "about:history";
    public const string BookmarksAddress = "about:bookmarks";

    public static bool TryNormalizeAddress(string address, out string normalizedAddress)
    {
        var trimmed = address.Trim();
        if (string.IsNullOrWhiteSpace(trimmed))
        {
            normalizedAddress = string.Empty;
            return false;
        }

        if (TryGetLibraryAddress(trimmed, out normalizedAddress))
        {
            return true;
        }

        if (Uri.TryCreate(trimmed, UriKind.Absolute, out var absoluteUri)
            && IsAllowedNavigationUri(absoluteUri))
        {
            normalizedAddress = absoluteUri.AbsoluteUri;
            return true;
        }

        if (HasExplicitUrlScheme(trimmed))
        {
            normalizedAddress = string.Empty;
            return false;
        }

        if (TryNormalizeLocalFilePath(trimmed, out normalizedAddress))
        {
            return true;
        }

        if (trimmed.Contains(' ', StringComparison.Ordinal))
        {
            normalizedAddress = string.Empty;
            return false;
        }

        var withHttps = $"https://{trimmed}";
        if (Uri.TryCreate(withHttps, UriKind.Absolute, out var httpsUri)
            && !string.IsNullOrWhiteSpace(httpsUri.Host))
        {
            normalizedAddress = httpsUri.AbsoluteUri;
            return true;
        }

        normalizedAddress = string.Empty;
        return false;
    }

    internal static bool HasExplicitUrlScheme(string address)
    {
        var separator = address.IndexOf("://", StringComparison.Ordinal);
        return separator > 0 && Uri.CheckSchemeName(address[..separator]);
    }

    public static bool TryNormalizeLocalFilePath(string path, out string normalizedAddress)
    {
        var trimmed = path.Trim();
        if (string.IsNullOrWhiteSpace(trimmed) || !Path.IsPathFullyQualified(trimmed))
        {
            normalizedAddress = string.Empty;
            return false;
        }

        try
        {
            var fileUri = new Uri(Path.GetFullPath(trimmed));
            if (IsAllowedNavigationUri(fileUri))
            {
                normalizedAddress = fileUri.AbsoluteUri;
                return true;
            }
        }
        catch (ArgumentException)
        {
        }
        catch (NotSupportedException)
        {
        }
        catch (PathTooLongException)
        {
        }

        normalizedAddress = string.Empty;
        return false;
    }

    public static bool IsHomeAddress(string address)
    {
        var trimmed = address.Trim();
        return string.Equals(trimmed, HomeAddress, StringComparison.OrdinalIgnoreCase)
            || string.Equals(trimmed, LegacyHomeAddress, StringComparison.OrdinalIgnoreCase);
    }

    public static string GetAddressBarText(string address, string? pendingAddress = null)
    {
        var displayAddress = pendingAddress ?? address;
        return IsHomeAddress(displayAddress) ? string.Empty : displayAddress;
    }

    public static bool IsHistoryAddress(string address)
    {
        var trimmed = address.Trim();
        return string.Equals(trimmed, HistoryAddress, StringComparison.OrdinalIgnoreCase)
            || string.Equals(trimmed, "actro://history", StringComparison.OrdinalIgnoreCase);
    }

    public static bool IsBookmarksAddress(string address)
    {
        var trimmed = address.Trim();
        return string.Equals(trimmed, BookmarksAddress, StringComparison.OrdinalIgnoreCase)
            || string.Equals(trimmed, "actro://bookmarks", StringComparison.OrdinalIgnoreCase);
    }

    public static bool TryGetLibraryAddress(string address, out string canonicalAddress)
    {
        canonicalAddress = IsHistoryAddress(address) ? HistoryAddress
            : IsBookmarksAddress(address) ? BookmarksAddress
            : string.Empty;
        return canonicalAddress.Length != 0;
    }

    public static bool IsInternalAddress(string address)
    {
        return IsHomeAddress(address) || IsHistoryAddress(address) || IsBookmarksAddress(address);
    }

    internal static bool IsInternalHistoryAddress(string address)
    {
        var trimmed = address.Trim();
        return trimmed.StartsWith("about:", StringComparison.OrdinalIgnoreCase)
            || trimmed.StartsWith("actro:", StringComparison.OrdinalIgnoreCase)
            || (Uri.TryCreate(trimmed, UriKind.Absolute, out var uri) && IsWrappedInternalPage(uri));
    }

    public static bool IsAllowedNavigationAddress(string address)
    {
        return Uri.TryCreate(address.Trim(), UriKind.Absolute, out var uri)
            && IsAllowedNavigationUri(uri);
    }

    public static bool IsAllowedNavigationUri(Uri uri)
    {
        return uri.Scheme is "file" or "about"
            || ((uri.Scheme is "http" or "https") && !IsWrappedInternalPage(uri));
    }

    private static bool IsWrappedInternalPage(Uri uri) =>
        (uri.Scheme is "http" or "https") && (uri.Host is "actro" or "actr")
        && uri.AbsolutePath.StartsWith("//about:", StringComparison.OrdinalIgnoreCase);

    /// <summary>
    /// WebView2 surfaces NavigateToString content as a data:text/html
    /// navigation (older runtimes reported about:blank). Only these exact
    /// shapes may bypass the address allow-list, and only while the tab
    /// has a pending app-generated document — arbitrary data: URIs stay
    /// blocked for top-level navigation, matching Chrome behavior.
    /// </summary>
    public static bool IsGeneratedDocumentUri(string uri)
    {
        var trimmed = uri.Trim();
        return trimmed.StartsWith("data:text/html", StringComparison.OrdinalIgnoreCase)
            || string.Equals(trimmed, "about:blank", StringComparison.OrdinalIgnoreCase);
    }
}
