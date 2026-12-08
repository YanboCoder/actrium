#if ACTRIUM_CORE_BINDINGS
using System.Net;
using System.Text;
using uniffi.actrium_core;

namespace Actrium.Windows;

internal sealed record DiscoveredRealm(
    string Address, RealmProfileInfo Profile, bool IsOpen, string AuthorityPins, string ProfileState, string ProfileBody);

internal sealed class ActrRealmDiscovery(string root, HttpClient? client = null)
{
    private static readonly HttpClient DiscoveryClient = new(new HttpClientHandler { AllowAutoRedirect = false });
    private static readonly UTF8Encoding DocumentEncoding = new(false, true);
    private const int MaximumDocumentBytes = 1024 * 1024;
    private readonly ActrRealmTrustStore trust = new(root);
    private readonly HttpClient http = client ?? DiscoveryClient;

    public ActrRealmAddress ParseAddress(string input) => ActrRealmAddress.Parse(input, trust.InstallationId());

    public bool IsCurrent(DiscoveredRealm realm) => trust.IsCurrent(realm);

    public async Task<DiscoveredRealm> LoadProfileAsync(ActrRealmAddress address, CancellationToken cancellation = default)
    {
        var authority = await LoadAuthorityAsync(address, cancellation).ConfigureAwait(false);
        var endpoint = new UriBuilder(authority.descriptor.realmsHref);
        endpoint.Path = endpoint.Path.TrimEnd('/') + "/" + Uri.EscapeDataString(address.RealmId);

        try
        {
            return await LoadTrustedProfileAsync(address, authority, endpoint.Uri, cancellation).ConfigureAwait(false);
        }
        catch (CoreException.RealmRetired error)
        {
            throw new InvalidDataException("This Realm has been retired.", error);
        }
        catch (CoreException error)
        {
            throw new InvalidDataException("The Realm Profile could not be verified.", error);
        }
        catch (Exception error) when (IsDownloadFailure(error, cancellation))
        {
            throw DownloadFailure("The Realm Profile", error);
        }
    }

    private async Task<RealmAuthorityAcceptance> LoadAuthorityAsync(ActrRealmAddress address, CancellationToken cancellation)
    {
        try
        {
            var body = await FetchAsync(address.DiscoveryUri, cancellation).ConfigureAwait(false);
            return trust.AcceptAuthority(address, body, cancellation);
        }
        catch (CoreException error)
        {
            throw new InvalidDataException("The Realm Authority information could not be verified.", error);
        }
        catch (Exception error) when (IsDownloadFailure(error, cancellation))
        {
            throw DownloadFailure("The Realm Authority", error);
        }
    }

    internal static bool IsDownloadFailure(Exception error, CancellationToken cancellation) =>
        error is HttpRequestException or DecoderFallbackException
        || error is OperationCanceledException && !cancellation.IsCancellationRequested;

    internal static InvalidDataException DownloadFailure(string subject, Exception error) => new(error switch
    {
        HttpRequestException { StatusCode: { } status } => $"{subject} server returned HTTP {(int)status}.",
        OperationCanceledException => $"{subject} request timed out.",
        DecoderFallbackException => $"{subject} response is not valid UTF-8.",
        _ => $"{subject} could not be downloaded.",
    }, error);

    private async Task<DiscoveredRealm> LoadTrustedProfileAsync(ActrRealmAddress address, RealmAuthorityAcceptance authority,
        Uri endpoint, CancellationToken cancellation)
    {
        try
        {
            var body = await FetchAsync(endpoint, cancellation).ConfigureAwait(false);
            return trust.AcceptProfile(address, authority, body, cancellation);
        }
        catch (Exception error) when (error is CoreException.RealmProfileInvalid or HttpRequestException or DecoderFallbackException)
        {
            if (trust.RecoverProfile(address, authority, cancellation) is { } recovered)
                return recovered;
            throw;
        }
    }

    internal async Task<string> FetchAsync(Uri uri, CancellationToken cancellation) =>
        DocumentEncoding.GetString(await FetchBytesAsync(uri, MaximumDocumentBytes, cancellation).ConfigureAwait(false));

    internal async Task<byte[]> FetchBytesAsync(Uri uri, int maximumBytes, CancellationToken cancellation)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellation);
        timeout.CancelAfter(TimeSpan.FromSeconds(15));
        for (var redirects = 0; redirects <= 4; redirects++)
        {
            timeout.Token.ThrowIfCancellationRequested();
            RequireHttps(uri);
            using var reply = await http.GetAsync(uri, HttpCompletionOption.ResponseHeadersRead, timeout.Token)
                .ConfigureAwait(false);
            if (reply.StatusCode is HttpStatusCode.Moved or HttpStatusCode.Redirect or HttpStatusCode.RedirectMethod
                or HttpStatusCode.TemporaryRedirect or HttpStatusCode.PermanentRedirect)
            {
                var location = reply.Headers.Location ?? throw new InvalidDataException("The Realm redirect has no destination.");
                uri = new Uri(uri, location);
                continue;
            }
            reply.EnsureSuccessStatusCode();
            return await ReadBytesAsync(reply.Content, maximumBytes, timeout.Token).ConfigureAwait(false);
        }
        throw new InvalidDataException("Realm discovery received too many redirects.");
    }

    private static void RequireHttps(Uri address)
    {
        if (!address.IsAbsoluteUri || address.Scheme != Uri.UriSchemeHttps || address.UserInfo.Length != 0
            || address.Host.Length == 0)
            throw new InvalidDataException("Realm discovery requires HTTPS without embedded credentials.");
    }

    private static async Task<byte[]> ReadBytesAsync(HttpContent content, int maximumBytes, CancellationToken cancellation)
    {
        if (content.Headers.ContentLength > maximumBytes)
            throw ResponseTooLarge(maximumBytes);
        await using var input = await content.ReadAsStreamAsync(cancellation).ConfigureAwait(false);
        using var output = new MemoryStream();
        var buffer = new byte[8192];
        int read;
        while ((read = await input.ReadAsync(buffer, cancellation).ConfigureAwait(false)) != 0)
        {
            if (output.Length + read > maximumBytes)
                throw ResponseTooLarge(maximumBytes);
            output.Write(buffer, 0, read);
        }
        return output.ToArray();
    }

    private static Exception ResponseTooLarge(int maximumBytes)
    {
        const string message = "The ACTR response exceeds the size limit.";
        return maximumBytes == ActrPackageLoader.MaximumArchiveBytes
            ? new ActrOpenException(ActrOpenFailure.PackageTooLarge, message)
            : new InvalidDataException(message);
    }
}
#endif
