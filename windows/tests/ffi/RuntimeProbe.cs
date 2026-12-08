#if ACTR_RUNTIME_BINDINGS
using System.Net;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using Actrium.Windows;
using uniffi.actr;
using uniffi.actrium_core;
using Runtime = uniffi.actr.ActrMethods;

internal static class RuntimeProbe
{
    public static async Task RunAsync(byte[] archive, byte[] key, RealmProfileInfo profile, string fixtures)
    {
        VerifyIdentity(fixtures, profile.realmName);
        var serviceType = Runtime.VerifyRealmFront(archive, key, profile.packageType, profile.serviceType);
        CoreProbe.Equal("echo", serviceType.Name);
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(15));
        using var issuer = new TcpListener(IPAddress.Loopback, 0);
        issuer.Start();
        var port = ((IPEndPoint)issuer.LocalEndpoint).Port;
        using var signer = new ProbeSigner();
        using var membership = new RealmMembership(
            profile.realmName, profile.providerId, $"http://127.0.0.1:{port}", signer, true);
        var invite = await File.ReadAllTextAsync(Path.Combine(fixtures, "invite.txt"), timeout.Token);
        await CheckMembershipAsync(membership, issuer, profile.realmName, invite, timeout.Token);
        CoreProbe.Equal(1, signer.PublicKeyCalls);
        CoreProbe.Equal(3, signer.SignCalls);

        var missingPath = Path.Combine(Path.GetTempPath(), $"actrium-probe-{Guid.NewGuid():N}.toml");
        try
        {
            using var node = await ActrNode.NewFromFrontWithMembership(
                missingPath, archive, serviceType, membership, null).WaitAsync(timeout.Token);
        }
        catch (ActrException.Config)
        {
            Console.WriteLine("[ok] libactr Front verification, signer callback, membership and async node error");
            return;
        }
        throw new InvalidOperationException("Expected node construction to reject the missing runtime config.");
    }

    private static void VerifyIdentity(string fixtures, string realm)
    {
        var state = Path.Combine(fixtures, Guid.NewGuid().ToString("N"));
        try
        {
            var trust = new ActrRealmTrustStore(state);
            using var created = trust.OpenSigner(realm);
            using var reopened = new ActrRealmTrustStore(state).OpenSigner(realm);
            using var other = trust.OpenSigner("other@realm.example");
            CoreProbe.Equal(Convert.ToHexString(created.PublicKey()), Convert.ToHexString(reopened.PublicKey()));
            CoreProbe.Equal(false, created.PublicKey().SequenceEqual(other.PublicKey()));
            var protectedSeed = Directory.EnumerateFiles(state, "identity-*", SearchOption.AllDirectories).First();
            CoreProbe.Equal(true, File.ReadAllBytes(protectedSeed).Length > 32);
            Console.WriteLine("[ok] DPAPI-protected Realm identity survives reopen and is scoped by Realm");
        }
        finally
        {
            Directory.Delete(state, recursive: true);
        }
    }

    private static async Task CheckMembershipAsync(RealmMembership membership, TcpListener issuer, string realm,
        string invite, CancellationToken cancellation)
    {
        var request = ReplyAsync(issuer, "{\"members\":[]}", cancellation);
        var members = await membership.Members().WaitAsync(cancellation);
        using var body = JsonDocument.Parse(members);
        CoreProbe.Equal(0, body.RootElement.GetProperty("members").GetArrayLength());
        CoreProbe.Equal(("list_members", false), await request);

        var response = JsonSerializer.Serialize(new
        {
            realm,
            key_id = membership.KeyId(),
            member_id = "fixture",
            role = "viewer",
        });
        request = ReplyAsync(issuer, response, cancellation);
        await membership.Join("", "Windows probe").WaitAsync(cancellation);
        CoreProbe.Equal(("join", false), await request);
        request = ReplyAsync(issuer, response, cancellation);
        await membership.Join(invite, "Windows probe").WaitAsync(cancellation);
        CoreProbe.Equal(("join", true), await request);
    }

    private static async Task<(string? Operation, bool HasInvite)> ReplyAsync(
        TcpListener listener, string response, CancellationToken cancellation)
    {
        using var client = await listener.AcceptTcpClientAsync(cancellation);
        using var stream = client.GetStream();
        using var reader = new StreamReader(stream, Encoding.UTF8);
        CoreProbe.Equal("POST /membership HTTP/1.1", await reader.ReadLineAsync(cancellation));
        int? length = null;
        for (var line = await reader.ReadLineAsync(cancellation); !string.IsNullOrEmpty(line);
             line = await reader.ReadLineAsync(cancellation))
        {
            if (line.StartsWith("content-length:", StringComparison.OrdinalIgnoreCase))
                length = int.Parse(line.AsSpan("content-length:".Length).Trim());
        }
        if (length is not (> 0 and <= 16384))
            throw new InvalidDataException("The test Issuer expected a bounded request body.");

        var content = new char[length.Value];
        CoreProbe.Equal(content.Length, await reader.ReadBlockAsync(content, cancellation));
        using var request = JsonDocument.Parse(content);
        var reply = Encoding.ASCII.GetBytes(
            $"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {response.Length}\r\nConnection: close\r\n\r\n{response}");
        await stream.WriteAsync(reply, cancellation);
        return (request.RootElement.GetProperty("op").GetString(), request.RootElement.TryGetProperty("invite", out _));
    }

    private sealed class ProbeSigner : RealmClientSigner, IDisposable
    {
        private readonly byte[] seed = Runtime.RealmKeyGenerateSeed();
        private int publicKeyCalls;
        private int signCalls;

        public int PublicKeyCalls => Volatile.Read(ref publicKeyCalls);
        public int SignCalls => Volatile.Read(ref signCalls);

        public byte[] PublicKey()
        {
            Interlocked.Increment(ref publicKeyCalls);
            return Runtime.RealmKeyPublic(seed);
        }

        public byte[] Sign(byte[] payload)
        {
            Interlocked.Increment(ref signCalls);
            return Runtime.RealmKeySign(seed, payload);
        }

        public void Dispose() => CryptographicOperations.ZeroMemory(seed);
    }
}
#endif
