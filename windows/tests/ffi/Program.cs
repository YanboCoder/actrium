using System.IO.Compression;
using System.Security.Cryptography;
using uniffi.actrium_core;
using Core = uniffi.actrium_core.ActriumCoreMethods;

if (args.Length != 1)
{
    Console.Error.WriteLine("Usage: Actrium.Windows.FfiProbe <fixture-directory>");
    return 2;
}

try
{
    var probe = new CoreProbe(args[0]);
    var profile = probe.VerifyDiscovery();
    var (archive, key) = probe.VerifyDownloads(profile);
    await LocalPackageProbe.RunAsync(args[0]);
    await RealmProbe.RunAsync(args[0]);
#if ACTR_RUNTIME_BINDINGS
    await RuntimeProbe.RunAsync(archive, key, profile, args[0]);
    await RealmFrontProbe.RunAsync(args[0]);
    await LiveRealmServiceProbe.RunIfRequestedAsync(args[0]);
#endif
    return 0;
}
catch (Exception error)
{
    Console.Error.WriteLine(error);
    return 1;
}

internal sealed class CoreProbe(string fixtures)
{
    private const string RealmName = "echo@realm.example";
    private const string FrontType = "publisher.example/echo-front@1.0.0";

    public RealmProfileInfo VerifyDiscovery()
    {
        var installation = Core.GenerateInstallationId();
        Equal(26, installation.Length);
        var uri = Core.ParseActrUri("actr://realm.example/echo", installation);
        Equal("realm.example", uri.domain);
        Equal("echo", uri.realmId);
        Equal("https://realm.example/.well-known/actr", uri.discoveryUrl);
        Equal(false, uri.isLocal);
        Throws<CoreException.AuthorityDescriptorInvalid>(() => Core.ParseActrUri("https://realm.example/echo", installation));
        Equal(RealmName, Core.DecodeActrInvite(Read("invite.txt")).realmName);
        Throws<CoreException.AuthorityDescriptorInvalid>(() => Core.DecodeActrInvite("ri_invalid"));
        Console.WriteLine("[ok] ACTR URI and invite parsing");

        var authority = Core.AcceptRealmAuthority(Read("authority.json"), uri.domain, null, null);
        Equal("https://realm.example/realm", authority.descriptor.realmsHref);
        Equal("realm-key", authority.descriptor.signingKeys.Single().id);
        Equal(authority.pinsJson, Core.AcceptRealmAuthority(Read("authority.json"), uri.domain, authority.pinsJson, null).pinsJson);
        Throws<CoreException.AuthorityDescriptorInvalid>(() =>
            Core.AcceptRealmAuthority(Read("authority.json"), "other.example", null, null));

        var profileDocument = Read("profile.json");
        RealmProfileUpdateInfo AcceptProfile(string name, string? state) =>
            Core.AcceptRealmProfileUpdate(profileDocument, name, authority.signedKeysJson, state, authority.pinsJson, null);

        var update = AcceptProfile(RealmName, null);
        var profile = update.profile ?? throw new InvalidOperationException("Expected an active Realm Profile.");
        Equal(RealmName, profile.realmName);
        Equal(FrontType, profile.packageType);
        Equal("realm-key", update.signingKeyId);
        Equal(update.frontSelectionKey, AcceptProfile(RealmName, update.stateJson).frontSelectionKey);
        Throws<CoreException.RealmProfileInvalid>(() => AcceptProfile("other@realm.example", null));
        Console.WriteLine("[ok] signed Authority and Realm Profile, pin reuse and Realm mismatch");
        return profile;
    }

    public (byte[] Archive, byte[] Key) VerifyDownloads(RealmProfileInfo profile)
    {
        var key = Bytes("package-key.bin");
        var wrongKey = Bytes("wrong-key.bin");
        var publisher = Core.AcceptRealmPackagePublisher(Read("publisher.json"), "publisher.example", null);
        Equal(Convert.ToBase64String(key), publisher.profile.packageSigningKeys.Single().publicKeyBase64);
        var rotated = Core.AcceptRealmPackagePublisher(Read("publisher-next.json"), "publisher.example", publisher.pinsJson);
        Equal(2UL, rotated.profile.profileSequence);
        var activeKey = rotated.profile.packageSigningKeys.Single(item => item.status == "active");
        Equal(Convert.ToBase64String(wrongKey), activeKey.publicKeyBase64);
        Throws<CoreException>(() => Core.AcceptRealmPackagePublisher(Read("publisher.json"), "publisher.example", rotated.pinsJson));
        Console.WriteLine("[ok] signed Publisher and package-key rotation");

        var archive = Bytes("echo-front.zip");
        var guest = Bytes("workload/guest.js");
        var verified = Core.VerifyActrPackage(archive, key);
        Equal("workload/guest.js", verified.manifest.entry);
        Equal(FrontType, verified.manifest.appId);
        Equal("keel.guest/1", verified.workloadProfile);
        Equal(Convert.ToHexString(guest), Convert.ToHexString(verified.workloadBytes));
        Equal(profile.packageSha256, Convert.ToHexString(SHA256.HashData(archive)).ToLowerInvariant());
        Equal(FrontType, Core.VerifyRealmFrontPackage(archive, key, profile).manifest.appId);
        Equal(16, Core.StableContentFingerprint(Read("workload/guest.js")).Length);
        Throws<ActrPackageVerificationException.InvalidPublicKey>(() => Core.VerifyActrPackage(archive, new byte[31]));
        Throws<ActrPackageVerificationException.InvalidPackage>(() => Core.VerifyActrPackage(archive, wrongKey));
        Throws<ActrPackageVerificationException.InvalidPackage>(() => Core.VerifyActrPackage(
            ReplaceEntry(archive, "workload/guest.js", "workload/guest.js", "changed"u8.ToArray()), key));
        Throws<ActrPackageVerificationException.InvalidPackage>(() => Core.VerifyActrPackage(
            ReplaceEntry(archive, "workload/guest.js", "../outside.js", guest), key));
        Console.WriteLine("[ok] signed Front, Realm digest, structured archive failures and content fingerprint");
        return (archive, key);
    }

    private string Read(string file) => File.ReadAllText(Path.Combine(fixtures, file));

    private byte[] Bytes(string file) => File.ReadAllBytes(Path.Combine(fixtures, file));

    private static byte[] ReplaceEntry(byte[] source, string original, string replacement, byte[] contents)
    {
        using var input = new ZipArchive(new MemoryStream(source), ZipArchiveMode.Read);
        using var output = new MemoryStream();
        using (var zip = new ZipArchive(output, ZipArchiveMode.Create, leaveOpen: true))
        {
            foreach (var entry in input.Entries)
            {
                var replace = entry.FullName == original;
                using var target = zip.CreateEntry(
                    replace ? replacement : entry.FullName, CompressionLevel.NoCompression).Open();
                if (replace)
                {
                    target.Write(contents);
                    continue;
                }

                using var stream = entry.Open();
                stream.CopyTo(target);
            }
        }
        return output.ToArray();
    }

    internal static void Equal<T>(T expected, T actual)
    {
        if (!EqualityComparer<T>.Default.Equals(expected, actual))
            throw new InvalidOperationException($"Expected {expected}, got {actual}.");
    }

    private static void Throws<T>(Action test) where T : Exception
    {
        try
        {
            test();
        }
        catch (T)
        {
            return;
        }
        throw new InvalidOperationException($"Expected {typeof(T).Name}.");
    }
}
