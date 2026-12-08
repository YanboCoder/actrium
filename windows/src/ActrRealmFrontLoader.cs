#if ACTRIUM_CORE_BINDINGS && ACTRIUM_RUNTIME_BINDINGS
using uniffi.actr;
using uniffi.actrium_core;
using Core = uniffi.actrium_core.ActriumCoreMethods;
using Runtime = uniffi.actr.ActrMethods;

namespace Actrium.Windows;

internal sealed record VerifiedRealmFront(
    VerifiedActrLaunch Launch, ActrType ServiceType, string PublisherIdentity, string PublisherDomain,
    PublisherPackageKeyInfo SigningKey, LocalRealmFront? LocalPolicy) : IDisposable
{
    public void Dispose() => Launch.Dispose();
}

internal sealed class ActrRealmFrontLoader(string root, string? packageRoot = null, HttpClient? client = null)
{
    private readonly ActrPackageLoader packages = new(root, packageRoot);
    private readonly ActrRealmDiscovery discovery = new(root, client);
    private readonly ActrRealmTrustStore trust = new(root);

    public async Task<VerifiedRealmFront> OpenAsync(DiscoveredRealm realm, string? localFile = null,
        CancellationToken cancellation = default)
    {
        RequireCurrentRealm(realm, cancellation);
        var publisher = await LoadPublisherAsync(realm, cancellation).ConfigureAwait(false);
        var localPolicy = LocalPolicy(realm);
        var archive = localPolicy is null
            ? await FetchFixedArchiveAsync(realm.Profile, cancellation).ConfigureAwait(false)
            : await ReadSelectedArchiveAsync(localFile, cancellation).ConfigureAwait(false);
        return PrepareVerifiedFront(realm, publisher, archive, localPolicy, cancellation);
    }

    private async Task<PublisherProfileInfo> LoadPublisherAsync(DiscoveredRealm realm, CancellationToken cancellation)
    {
        try
        {
            var publisherDomain = Core.ParseActrType(realm.Profile.packageType).publisher;
            var publisherUrl = new Uri($"https://{publisherDomain}/.well-known/actr");
            var descriptor = await discovery.FetchAsync(publisherUrl, cancellation).ConfigureAwait(false);
            return trust.UseLock(() =>
            {
                RequireCurrentRealm(realm, cancellation);
                using var storage = OpenPublisherStore();
                return storage.AcceptPublisherProfile(descriptor, publisherDomain, null, null).profile;
            });
        }
        catch (Exception error) when (ActrRealmDiscovery.IsDownloadFailure(error, cancellation))
        {
            throw ActrRealmDiscovery.DownloadFailure("The Publisher profile", error);
        }
        catch (GuestLocalStorageException.IdentityChanged error)
        {
            throw new InvalidDataException("The Publisher identity changed without a trusted link to its previous identity.", error);
        }
        catch (GuestLocalStorageException.DatabaseFailure error)
        {
            throw new InvalidDataException("The saved Publisher trust information could not be updated.", error);
        }
        catch (Exception error) when (error is CoreException or GuestLocalStorageException)
        {
            throw new ActrOpenException(ActrOpenFailure.PublisherUnverified, "The Publisher profile could not be verified.", error);
        }
    }

    public static LocalRealmFront? LocalPolicy(DiscoveredRealm realm) =>
        realm.Profile.packages.Single(package => package.reference == realm.Profile.frontPackage).localPath;

    public bool IsCurrent(DiscoveredRealm realm, VerifiedRealmFront front) =>
        trust.UseLock(() => discovery.IsCurrent(realm) && PublisherIsCurrent(front));

    public void CommitInstalledProfile(DiscoveredRealm realm, VerifiedRealmFront front, bool remember) =>
        trust.CommitProfile(realm, () => PublisherIsCurrent(front), remember);

    private bool PublisherIsCurrent(VerifiedRealmFront front)
    {
        try
        {
            using var storage = OpenPublisherStore();
            var publisher = storage.AcceptedPublishers([front.PublisherDomain]).Single();
            return publisher.storageIdentity == front.PublisherIdentity
                && AllowedKeys(publisher, front.LocalPolicy).Any(key => key.id == front.SigningKey.id
                    && key.publicKeyBase64 == front.SigningKey.publicKeyBase64);
        }
        catch (GuestLocalStorageException error)
        {
            throw new InvalidDataException("The accepted Publisher profile is unavailable.", error);
        }
    }

    private VerifiedRealmFront PrepareVerifiedFront(DiscoveredRealm realm, PublisherProfileInfo publisher,
        byte[] archive, LocalRealmFront? localPolicy, CancellationToken cancellation)
    {
        ActrPackageVerificationException.InvalidPackage? verificationError = null;
        foreach (var signingKey in AllowedKeys(publisher, localPolicy))
        {
            cancellation.ThrowIfCancellationRequested();
            var key = Convert.FromBase64String(signingKey.publicKeyBase64);
            VerifiedActrPackageInfo verified;
            try
            {
                verified = Core.VerifyRealmFrontPackage(archive, key, realm.Profile);
            }
            catch (ActrPackageVerificationException.InvalidPackage error)
            {
                verificationError = error;
                continue;
            }
            ActrType service;
            try
            {
                service = Runtime.VerifyRealmFront(archive, key, realm.Profile.packageType, realm.Profile.serviceType);
            }
            catch (ActrException error)
            {
                throw new InvalidDataException("The application package does not match the Realm's signed Front and Service selection.", error);
            }
            var identity = publisher.storageIdentity ?? throw new InvalidDataException("Publisher storage identity is missing.");
            var launch = packages.PrepareLaunch(archive, verified, key, cancellation);
            var front = new VerifiedRealmFront(launch, service, identity, publisher.domain, signingKey, localPolicy);
            try
            {
                cancellation.ThrowIfCancellationRequested();
                if (!IsCurrent(realm, front))
                    throw new InvalidDataException("Publisher or Realm trust changed during Front verification.");
                return front;
            }
            catch
            {
                front.Dispose();
                throw;
            }
        }
        if (verificationError is null)
            throw new ActrOpenException(ActrOpenFailure.PublisherUnverified, "The Publisher has no trusted signing key allowed for this Realm Front.");
        throw new InvalidDataException($"The Realm application package could not be verified. {verificationError.Message}", verificationError);
    }

    private async Task<byte[]> FetchFixedArchiveAsync(RealmProfileInfo profile, CancellationToken cancellation)
    {
        var digest = profile.packageSha256.ToLowerInvariant();
        if (digest.Length != 64 || !digest.All(Uri.IsHexDigit))
            throw new InvalidDataException("The Realm Profile does not contain a valid Front digest.");

        try
        {
            var cached = await ActrPackageLoader.ReadArchiveAsync(packages.CachedArchivePath(digest), cancellation).ConfigureAwait(false);
            if (ActrPackageLoader.ArchiveDigest(cached) == digest)
                return cached;
        }
        catch (Exception error) when (error is FileNotFoundException or DirectoryNotFoundException or InvalidDataException
            or ActrOpenException { Code: ActrOpenFailure.PackageTooLarge })
        {
            // A missing or unusable cache entry is replaced with a freshly verified download.
        }
        byte[] remote;
        try
        {
            remote = await discovery.FetchBytesAsync(new Uri(profile.packageHref),
                ActrPackageLoader.MaximumArchiveBytes, cancellation).ConfigureAwait(false);
        }
        catch (Exception error) when (ActrRealmDiscovery.IsDownloadFailure(error, cancellation))
        {
            throw ActrRealmDiscovery.DownloadFailure("The Realm application package", error);
        }
        if (ActrPackageLoader.ArchiveDigest(remote) != digest)
            throw new ActrOpenException(ActrOpenFailure.DigestMismatch, "The Front download does not match the signed Realm digest.");
        return remote;
    }

    private static Task<byte[]> ReadSelectedArchiveAsync(string? localFile, CancellationToken cancellation)
    {
        if (localFile is null)
            throw new InvalidDataException("Choose the local Front file selected by the Realm.");
        return ActrPackageLoader.ReadArchiveAsync(localFile, cancellation, requireLocalFile: true);
    }

    private void RequireCurrentRealm(DiscoveredRealm realm, CancellationToken cancellation)
    {
        cancellation.ThrowIfCancellationRequested();
        if (!discovery.IsCurrent(realm))
            throw new InvalidDataException("The Realm Profile changed during Front verification.");
    }

    private GuestLocalStorage OpenPublisherStore()
    {
        var data = Path.Combine(root, "actr");
        Directory.CreateDirectory(data);
        return new GuestLocalStorage(Path.Combine(data, "guest-storage.db"));
    }

    private static IEnumerable<PublisherPackageKeyInfo> AllowedKeys(PublisherProfileInfo publisher, LocalRealmFront? localPolicy) =>
        publisher.packageSigningKeys.Where(key =>
            localPolicy is null
                ? key.status is "active" or "retired"
                : key.id == localPolicy.signingKeyId
                    && (key.status == "active" || !localPolicy.allowRebuild && key.status == "retired"));
}
#endif
