#if ACTRIUM_CORE_BINDINGS && ACTRIUM_RUNTIME_BINDINGS
using System.Collections.Concurrent;
using System.Security.Cryptography;
using System.Text.Json;
using uniffi.actr;
using uniffi.actrium_core;
using Core = uniffi.actrium_core.ActriumCoreMethods;
using Runtime = uniffi.actr.ActrMethods;

namespace Actrium.Windows;

internal sealed class RealmDeviceSigner(byte[] seed) : RealmClientSigner, IDisposable
{
    public byte[] PublicKey() => Runtime.RealmKeyPublic(seed);
    public byte[] Sign(byte[] payload) => Runtime.RealmKeySign(seed, payload);
    public void Dispose() => CryptographicOperations.ZeroMemory(seed);
}

internal sealed class ActrRealmAdmission(string root)
{
    private static readonly ConcurrentDictionary<string, SemaphoreSlim> RealmQueues = new(StringComparer.Ordinal);
    private readonly ActrRealmTrustStore trust = new(root);

    public async Task AdmitAsync(ActrRealmAddress address, DiscoveredRealm realm, CancellationToken cancellation)
    {
        var queueKey = Path.GetFullPath(root).ToUpperInvariant() + "\0" + address.RealmName;
        var gate = RealmQueues.GetOrAdd(queueKey, _ => new SemaphoreSlim(1, 1));
        await gate.WaitAsync(cancellation).ConfigureAwait(false);
        try
        {
            await AdmitUnderGateAsync(address, realm, cancellation).ConfigureAwait(false);
        }
        finally
        {
            gate.Release();
        }
    }

    private async Task AdmitUnderGateAsync(ActrRealmAddress address, DiscoveredRealm realm, CancellationToken cancellation)
    {
        VerifyCurrent(realm, cancellation);
        var profile = realm.Profile;
        using var signer = trust.OpenSigner(profile.realmName);
        using var membership = new RealmMembership(
            profile.realmName, profile.providerId, profile.issuerUrl, signer, allowInsecureDevelopment: false);
        var scope = string.Join('\0', profile.realmName, profile.providerId, profile.issuerUrl, membership.KeyId());
        if (!address.ExplicitInvite && await HasMembershipAsync(membership, profile.realmName, scope).ConfigureAwait(false))
        {
            VerifyCurrent(realm, cancellation);
            return;
        }

        if (address.Invite is { } invite)
            RequireInviteForRealm(invite, profile.realmName);
        else if (!realm.IsOpen)
            throw new ActrOpenException(ActrOpenFailure.InviteRequired, "This Realm requires an invite.");

        VerifyCurrent(realm, cancellation);
        try
        {
            // The Issuer may complete the join after the navigation is cancelled.
            await membership.Join(address.Invite ?? "", "Actrium Windows").ConfigureAwait(false);
        }
        catch (RealmMembershipException error)
        {
            throw AdmissionError(error);
        }
        trust.ConfirmMembership(scope);
        VerifyCurrent(realm, cancellation);
    }

    private async Task<bool> HasMembershipAsync(RealmMembership membership, string realm, string scope)
    {
        if (trust.HasMembership(scope))
            return true;
        string result;
        try
        {
            result = await membership.Members().ConfigureAwait(false);
        }
        catch (RealmMembershipException.Rejected error) when (error.status == 403 && error.code == "client_unknown")
        {
            return false;
        }
        catch (RealmMembershipException error)
        {
            throw AdmissionError(error);
        }
        if (!ReplyConfirmsMembership(result, realm, membership.KeyId()))
            throw new InvalidDataException("The Realm Issuer did not confirm membership for this device.");
        trust.ConfirmMembership(scope);
        return true;
    }

    private static bool ReplyConfirmsMembership(string result, string realm, string keyId)
    {
        using var document = JsonDocument.Parse(result);
        var reply = document.RootElement;
        return reply.ValueKind == JsonValueKind.Object
            && reply.TryGetProperty("realm", out var replyRealm) && replyRealm.ValueEquals(realm)
            && reply.TryGetProperty("members", out var members) && members.ValueKind == JsonValueKind.Array
            && members.EnumerateArray().Any(member => member.ValueKind == JsonValueKind.Object
                && member.TryGetProperty("status", out var status) && status.ValueEquals("active")
                && member.TryGetProperty("clients", out var clients) && clients.ValueKind == JsonValueKind.Array
                && clients.EnumerateArray().Any(client => client.ValueKind == JsonValueKind.Object
                    && client.TryGetProperty("key_id", out var key) && key.ValueEquals(keyId)
                    && client.TryGetProperty("revoked_at", out var revoked) && revoked.ValueKind == JsonValueKind.Null));
    }

    private void VerifyCurrent(DiscoveredRealm realm, CancellationToken cancellation)
    {
        cancellation.ThrowIfCancellationRequested();
        if (!trust.IsCurrent(realm))
            throw new InvalidOperationException("The Realm Profile changed during admission. Open the Realm again.");
    }

    private static void RequireInviteForRealm(string invite, string realm)
    {
        try
        {
            if (Core.DecodeActrInvite(invite).realmName != realm)
                throw new ActrOpenException(ActrOpenFailure.InviteRealmMismatch, "The invite belongs to a different ACTR Realm.");
        }
        catch (CoreException)
        {
            throw new ActrOpenException(ActrOpenFailure.InvalidLink, "The Realm invite code is invalid.");
        }
    }

    private static InvalidDataException AdmissionError(RealmMembershipException error) => error switch
    {
        RealmMembershipException.Uncertain => new InvalidDataException("The Realm Issuer did not confirm the result. Retry with the same invite.", error),
        RealmMembershipException.Rejected { code: "invite_used" } => new InvalidDataException("This Realm invite has already been used.", error),
        RealmMembershipException.Rejected { code: "invite_expired" } => new InvalidDataException("This Realm invite has expired.", error),
        RealmMembershipException.Rejected { code: "invite_revoked" } => new InvalidDataException("This Realm invite has been revoked.", error),
        RealmMembershipException.Rejected { code: "invite_realm_mismatch" } => new InvalidDataException("This invite belongs to a different Realm.", error),
        RealmMembershipException.Rejected rejection => new InvalidDataException($"The Realm Issuer refused admission (HTTP {rejection.status}).", error),
        _ => new InvalidDataException("The ACTR Realm membership request failed.", error),
    };
}
#endif
