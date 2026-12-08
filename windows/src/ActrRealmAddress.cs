using System.Text.Json;
using System.Text.RegularExpressions;
#if ACTRIUM_CORE_BINDINGS
using uniffi.actrium_core;
using Core = uniffi.actrium_core.ActriumCoreMethods;
#endif

namespace Actrium.Windows;

internal static class ActrAddressInput
{
    public static bool IsActrInput(string input)
    {
        var span = input.AsSpan().Trim();
        return span.StartsWith("actr://", StringComparison.OrdinalIgnoreCase)
            || span.StartsWith("ri_", StringComparison.Ordinal);
    }

    public static string GetPendingAddress(string input)
    {
        var text = input.Trim();
        if (text.Length > 8192 || !text.StartsWith("actr://", StringComparison.OrdinalIgnoreCase))
            return string.Empty;
        var (address, _) = StripInvite(text, extractInvite: false);
        return TryGetRestoreAddress(address, out _) ? address : string.Empty;
    }

    public static bool TryGetRestoreAddress(string address, out string restored)
    {
        restored = "";
        if (!Uri.TryCreate(address.Trim(), UriKind.Absolute, out var uri) || uri.UserInfo.Length != 0)
            return false;
        if (uri.Scheme == "actr" && uri.Host.Length != 0 && uri.Port == -1 && uri.AbsolutePath.Length > 1)
            restored = uri.GetLeftPart(UriPartial.Path);
        else if (uri.IsFile && string.Equals(Path.GetExtension(uri.LocalPath), ".actr", StringComparison.OrdinalIgnoreCase))
            restored = uri.GetLeftPart(UriPartial.Path);
        return restored.Length is > 0 and <= 8192;
    }

    internal static bool TryGetLocalRecordAddress(string address, out string restored)
    {
        if (!TryGetRestoreAddress(address, out restored))
            return false;

        restored = Regex.Replace(restored, "%[0-9a-fA-F]{2}", escape => escape.Value.ToUpperInvariant());
        return true;
    }

    internal static (string Address, string? Invite) StripInvite(string address, bool extractInvite = true)
    {
        var fragmentIndex = address.IndexOf('#');
        var queryEnd = fragmentIndex < 0 ? address.Length : fragmentIndex;
        var queryIndex = address.IndexOf('?', 0, queryEnd);
        if (queryIndex < 0)
            return (address, null);

        var remaining = new List<string>();
        var foundArgs = false;
        string? invite = null;
        foreach (var entry in address[(queryIndex + 1)..queryEnd].Split('&'))
        {
            var separator = entry.IndexOf('=');
            var name = separator < 0 ? entry : entry[..separator];
            if (Uri.UnescapeDataString(name) != "args")
            {
                remaining.Add(entry);
                continue;
            }
            if (extractInvite && !foundArgs && separator >= 0)
                invite = ReadInvite(Uri.UnescapeDataString(entry[(separator + 1)..]));
            foundArgs = true;
        }
        if (!foundArgs)
            return (address, null);
        var query = remaining.Count == 0 ? "" : "?" + string.Join('&', remaining);
        return (address[..queryIndex] + query + address[queryEnd..], invite);
    }

    private static string? ReadInvite(string json)
    {
        try
        {
            using var args = JsonDocument.Parse(json);
            if (args.RootElement.ValueKind == JsonValueKind.Object
                && args.RootElement.TryGetProperty("invite", out var value) && value.ValueKind == JsonValueKind.String)
            {
                var invite = value.GetString()!.Trim();
                return invite.Length == 0 ? null : invite;
            }
        }
        catch (JsonException)
        {
            return null;
        }
        return null;
    }
}

#if ACTRIUM_CORE_BINDINGS
internal sealed class ActrRealmAddress(
    string address, string domain, string realmId, Uri discoveryUri, string? invite, bool explicitInvite)
{
    public string Address { get; } = address;
    public string Domain { get; } = domain;
    public string RealmId { get; } = realmId;
    public Uri DiscoveryUri { get; } = discoveryUri;
    public string? Invite { get; } = invite;
    public bool ExplicitInvite { get; } = explicitInvite;
    public string RealmName => $"{RealmId}@{Domain}";

    public override string ToString() => Address;

    public static ActrRealmAddress Parse(string input, string installationId)
    {
        var text = input.Trim();
        var explicitInvite = text.StartsWith("ri_", StringComparison.Ordinal);
        var (address, invite) = explicitInvite ? (AddressFromInvite(text), text) : ActrAddressInput.StripInvite(text);
        try
        {
            var parsed = Core.ParseActrUri(address, installationId);
            if (parsed.isLocal || parsed.realmId is null || parsed.discoveryUrl is null)
                throw new InvalidDataException("Enter an ACTR Realm address.");
            return new ActrRealmAddress(address, parsed.domain, parsed.realmId,
                new Uri(parsed.discoveryUrl), invite, explicitInvite);
        }
        catch (CoreException error)
        {
            throw new InvalidDataException(error switch
            {
                CoreException.UriDomainInvalid => "The domain in the address is not a valid Realm domain.",
                CoreException.UriLabelInvalid => "The address is missing a valid Realm or Actor identifier.",
                CoreException.UriLegacyForm => "This ACTR address uses an outdated format.",
                CoreException.UriLocalRealmForeign => "This local Realm belongs to a different Actrium installation.",
                _ => "The ACTR Realm address is invalid.",
            }, error);
        }
    }

    private static string AddressFromInvite(string invite)
    {
        try
        {
            var name = Core.DecodeActrInvite(invite).realmName;
            var at = name.IndexOf('@');
            return $"actr://{name[(at + 1)..]}/{name[..at]}";
        }
        catch (CoreException)
        {
            throw new InvalidDataException("The Realm invite code is invalid.");
        }
    }
}
#endif
