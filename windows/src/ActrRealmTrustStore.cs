#if ACTRIUM_CORE_BINDINGS
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using uniffi.actrium_core;
using Core = uniffi.actrium_core.ActriumCoreMethods;
#if ACTRIUM_RUNTIME_BINDINGS
using Runtime = uniffi.actr.ActrMethods;
#endif

namespace Actrium.Windows;

internal sealed record SavedRealmProfile(string State, string Signer, Dictionary<string, string> Documents,
    bool AuthorityFallback, string? InstalledProfile = null);

internal sealed class ActrRealmTrustStore(string root)
{
    private const string ProfileRecordKind = "app-profile-v1";
    private readonly string directory = Path.Combine(Path.GetFullPath(root), "actr", "trust");

    public string InstallationId() => UseLock(() =>
    {
        var path = Path.Combine(directory, "installation.json");
        var id = Read<string>(path);
        if (id is null)
        {
            id = Core.GenerateInstallationId();
            Write(path, id);
        }
        Core.ValidateInstallationId(id);
        return id;
    });

    public RealmAuthorityAcceptance AcceptAuthority(ActrRealmAddress address, string body, CancellationToken cancellation) =>
        UseLock(() =>
        {
            cancellation.ThrowIfCancellationRequested();
            var path = RecordPath("authority", address.Domain);
            var previous = Read<RealmAuthorityAcceptance>(path);
            var accepted = Core.AcceptRealmAuthority(body, address.Domain, previous?.pinsJson, null);
            Write(path, accepted);
            return accepted;
        });

    public DiscoveredRealm AcceptProfile(ActrRealmAddress address, RealmAuthorityAcceptance authority, string body,
        CancellationToken cancellation) => UseLock(() =>
    {
        cancellation.ThrowIfCancellationRequested();
        CheckAuthority(address, authority);
        return AcceptProfileUnderLock(address, authority, body,
            ReadProfileBaseline(address.RealmName), authorityFallback: false);
    });

    public DiscoveredRealm? RecoverProfile(ActrRealmAddress address, RealmAuthorityAcceptance authority,
        CancellationToken cancellation) => UseLock(() =>
    {
        cancellation.ThrowIfCancellationRequested();
        CheckAuthority(address, authority);
        var previous = ReadProfileBaseline(address.RealmName);
        if (previous is null || !previous.AuthorityFallback && authority.descriptor.signingKeys.Any(item => item.id == previous.Signer))
            return null;
        var documents = previous.InstalledProfile is { } installed
            ? previous.Documents.Values.Append(installed).Distinct(StringComparer.Ordinal).ToArray()
            : previous.Documents.Values.ToArray();
        var recoverable = documents.Where(body => !IsLegacyProfileDocument(body)).ToArray();
        var recovered = Core.RecoverAppProfileBaseline(address.RealmName, authority.signedKeysJson, recoverable);
        return recovered is null ? null : AcceptProfileUnderLock(address, authority, recovered.body, previous, authorityFallback: true);
    });

    private SavedRealmProfile? ReadProfileBaseline(string realmName) =>
        Read<SavedRealmProfile>(RecordPath(ProfileRecordKind, realmName))
        ?? Read<SavedRealmProfile>(RecordPath("profile", realmName));

    private static bool IsLegacyProfileDocument(string body)
    {
        // Legacy documents can constrain an update, but cannot be opened as current Profiles.
        try
        {
            using var document = JsonDocument.Parse(body);
            return document.RootElement.ValueKind == JsonValueKind.Object
                && document.RootElement.TryGetProperty("schema", out var schema)
                && schema.ValueKind == JsonValueKind.String
                && schema.GetString() == "actr.realm/v1";
        }
        catch (JsonException error)
        {
            throw new InvalidDataException("An ACTR trust record is damaged.", error);
        }
    }

    public bool IsCurrent(DiscoveredRealm candidate) => UseLock(() => CurrentProfile(candidate) is not null);

    public void CommitProfile(DiscoveredRealm candidate, Func<bool> publisherIsCurrent, bool remember) => UseLock(() =>
    {
        var profile = CurrentProfile(candidate);
        if (profile is null || !publisherIsCurrent())
            throw new InvalidDataException("Publisher or Realm trust changed before the Front could be installed.");
        if (remember)
            Write(RecordPath(ProfileRecordKind, candidate.Profile.realmName), profile with { InstalledProfile = candidate.ProfileBody });
        return true;
    });

    private SavedRealmProfile? CurrentProfile(DiscoveredRealm candidate)
    {
        var domain = candidate.Profile.realmName[(candidate.Profile.realmName.IndexOf('@') + 1)..];
        var authority = Read<RealmAuthorityAcceptance>(RecordPath("authority", domain));
        var profile = Read<SavedRealmProfile>(RecordPath(ProfileRecordKind, candidate.Profile.realmName));
        return authority?.pinsJson == candidate.AuthorityPins && profile?.State == candidate.ProfileState ? profile : null;
    }

#if ACTRIUM_RUNTIME_BINDINGS
    public RealmDeviceSigner OpenSigner(string realm) => UseLock(() =>
    {
        var path = Path.Combine(directory, $"identity-{Hash(realm)}.dpapi");
        var entropy = SHA256.HashData(Encoding.UTF8.GetBytes(realm));
        byte[] seed;
        try
        {
            if (File.Exists(path))
            {
                var protectedSeed = File.ReadAllBytes(path);
                seed = ProtectedData.Unprotect(protectedSeed, entropy, DataProtectionScope.CurrentUser);
            }
            else
            {
                seed = Runtime.RealmKeyGenerateSeed();
                try
                {
                    var protectedSeed = ProtectedData.Protect(seed, entropy, DataProtectionScope.CurrentUser);
                    WriteAtomically(path, stream => stream.Write(protectedSeed));
                }
                catch
                {
                    CryptographicOperations.ZeroMemory(seed);
                    throw;
                }
            }
        }
        catch (CryptographicException error)
        {
            throw new InvalidDataException("Windows could not protect or open the installed Realm identity.", error);
        }
        if (seed.Length != 32)
        {
            CryptographicOperations.ZeroMemory(seed);
            throw new InvalidDataException("The installed Realm identity is damaged.");
        }
        return new RealmDeviceSigner(seed);
    });

    public bool HasMembership(string scope) =>
        UseLock(() => Read<string>(RecordPath("membership", scope)) == "confirmed");

    public void ConfirmMembership(string scope) => UseLock(() =>
    {
        Write(RecordPath("membership", scope), "confirmed");
        return true;
    });
#endif

    private DiscoveredRealm AcceptProfileUnderLock(ActrRealmAddress address, RealmAuthorityAcceptance authority,
        string body, SavedRealmProfile? previous, bool authorityFallback)
    {
        var update = Core.AcceptAppProfileUpdate(
            body, address.RealmName, authority.signedKeysJson, previous?.State, authority.pinsJson, previous?.InstalledProfile);
        var documents = previous?.Documents ?? new Dictionary<string, string>(StringComparer.Ordinal);
        var trusted = authority.descriptor.signingKeys.Select(key => key.id).ToHashSet(StringComparer.Ordinal);
        foreach (var removed in documents.Keys.Where(key => !trusted.Contains(key)).ToArray())
            documents.Remove(removed);
        documents[update.signingKeyId] = body;
        Write(RecordPath(ProfileRecordKind, address.RealmName),
            new SavedRealmProfile(update.stateJson, update.signingKeyId, documents, authorityFallback, previous?.InstalledProfile));

        if (update.profile is null)
            throw new CoreException.RealmRetired(address.RealmName);
        using var document = JsonDocument.Parse(body);
        var policy = document.RootElement.GetProperty("policy").GetProperty("membership").GetString();
        return new DiscoveredRealm(
            address.Address, update.profile, policy == "open", authority.pinsJson, update.stateJson, body);
    }

    private void CheckAuthority(ActrRealmAddress address, RealmAuthorityAcceptance authority)
    {
        var current = Read<RealmAuthorityAcceptance>(RecordPath("authority", address.Domain));
        if (current?.pinsJson != authority.pinsJson)
            throw new InvalidOperationException("The Realm Authority changed while discovering its Profile.");
    }

    private string RecordPath(string kind, string identity) => Path.Combine(directory, $"{kind}-{Hash(identity)}.json");

    internal T UseLock<T>(Func<T> action)
    {
        using var mutex = new Mutex(false, "Local\\Actrium.RealmTrust." + Hash(directory.ToUpperInvariant()));
        try
        {
            if (!mutex.WaitOne(TimeSpan.FromSeconds(5)))
                throw new IOException("The ACTR trust store is in use.");
        }
        catch (AbandonedMutexException)
        {
            // Records are replaced atomically, so an abandoned writer leaves a readable version.
        }
        try
        {
            Directory.CreateDirectory(directory);
            return action();
        }
        finally
        {
            mutex.ReleaseMutex();
        }
    }

    private static string Hash(string input) => Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(input)));

    private static T? Read<T>(string path) where T : class
    {
        try
        {
            using var stream = File.OpenRead(path);
            return JsonSerializer.Deserialize<T>(stream)
                ?? throw new InvalidDataException("An ACTR trust record is empty.");
        }
        catch (FileNotFoundException)
        {
            return null;
        }
        catch (JsonException error)
        {
            throw new InvalidDataException("An ACTR trust record is damaged.", error);
        }
    }

    private static void Write<T>(string path, T record) =>
        WriteAtomically(path, stream => JsonSerializer.Serialize(stream, record));

    private static void WriteAtomically(string path, Action<FileStream> write)
    {
        var staging = path + "." + Guid.NewGuid().ToString("N");
        try
        {
            using (var stream = new FileStream(staging, FileMode.CreateNew, FileAccess.Write))
                write(stream);
            File.Move(staging, path, overwrite: true);
        }
        finally
        {
            File.Delete(staging);
        }
    }
}
#endif
