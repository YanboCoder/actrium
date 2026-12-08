using System.Net;
using System.Text;
using Actrium.Windows;

internal static class RealmProbe
{
    public static async Task RunAsync(string fixtures)
    {
        var state = Path.Combine(fixtures, Guid.NewGuid().ToString("N"));
        var invite = await File.ReadAllTextAsync(Path.Combine(fixtures, "invite.txt"));
        var authority = await File.ReadAllTextAsync(Path.Combine(fixtures, "authority.json"));
        var profile = await File.ReadAllTextAsync(Path.Combine(fixtures, "profile.json"));
        using var handler = new DocumentHandler(authority, profile);
        using var http = new HttpClient(handler);
        try
        {
            var discovery = new ActrRealmDiscovery(state, http);
            var args = Uri.EscapeDataString("{\"invite\":\"" + invite + "\"}");
            var link = discovery.ParseAddress("actr://realm.example/echo?args=" + args + "&channel=stable");
            CoreProbe.Equal(invite, link.Invite);
            CoreProbe.Equal("actr://realm.example/echo?channel=stable", link.Address);
            CoreProbe.Equal(false, link.ExplicitInvite);
            var pasted = discovery.ParseAddress(invite);
            CoreProbe.Equal("actr://realm.example/echo", pasted.Address);
            CoreProbe.Equal(true, pasted.ExplicitInvite);
            await VerifyDiscoveryAsync(discovery, handler, link);
            await VerifyRevocationAsync(state, fixtures, http, handler);
            foreach (var file in Directory.EnumerateFiles(state, "*", SearchOption.AllDirectories))
                CoreProbe.Equal(false, (await File.ReadAllTextAsync(file)).Contains(invite, StringComparison.Ordinal));
            Console.WriteLine("[ok] Windows Realm URL discovery, durable trust, invite privacy and cancellation");
        }
        finally
        {
            if (Directory.Exists(state))
                Directory.Delete(state, recursive: true);
        }
    }

    private static async Task VerifyRevocationAsync(string state, string fixtures, HttpClient http, DocumentHandler handler)
    {
        string Read(string file) => File.ReadAllText(Path.Combine(fixtures, file));
        var discovery = new ActrRealmDiscovery(Path.Combine(state, "revocation"), http);
        var address = discovery.ParseAddress("actr://realm.example/echo");
        handler.InsecureRedirect = false;
        handler.Authority = Read("authority-with-fallback.json");
        handler.Profile = Read("profile-fallback.json");
        CoreProbe.Equal(1UL, (await discovery.LoadProfileAsync(address)).Profile.sequence);
        handler.Profile = Read("profile-new.json");
        var former = await discovery.LoadProfileAsync(address);
        CoreProbe.Equal(2UL, former.Profile.sequence);
        handler.Authority = Read("authority-revoked.json");
        var recovered = await discovery.LoadProfileAsync(address);
        CoreProbe.Equal(1UL, recovered.Profile.sequence);
        CoreProbe.Equal(false, discovery.IsCurrent(former));
        CoreProbe.Equal(1UL, (await discovery.LoadProfileAsync(address)).Profile.sequence);
        handler.Profile = Read("profile-retired.json");
        await RejectAsync(() => discovery.LoadProfileAsync(address));
        CoreProbe.Equal(false, discovery.IsCurrent(recovered));
        handler.Profile = Read("profile-fallback.json");
        await RejectAsync(() => discovery.LoadProfileAsync(address));
    }

    private static async Task VerifyDiscoveryAsync(ActrRealmDiscovery discovery, DocumentHandler handler, ActrRealmAddress link)
    {
        var result = await discovery.LoadProfileAsync(link);
        CoreProbe.Equal("echo@realm.example", result.Profile.realmName);
        CoreProbe.Equal(false, result.IsOpen);
        CoreProbe.Equal(true, discovery.IsCurrent(result));
        CoreProbe.Equal("https://realm.example/realm/echo", handler.LastAddress);
        handler.NotFoundPath = "/.well-known/actr";
        await RejectAsync(() => discovery.LoadProfileAsync(link), "The Realm Authority server returned HTTP 404.");
        handler.NotFoundPath = "/realm/echo";
        await RejectAsync(() => discovery.LoadProfileAsync(link), "The Realm Profile server returned HTTP 404.");
        handler.NotFoundPath = null;
        var mismatch = discovery.ParseAddress("actr://realm.example/other");
        await RejectAsync(() => discovery.LoadProfileAsync(mismatch), "The Realm Profile could not be verified.");
        handler.InsecureRedirect = true;
        await RejectAsync(() => discovery.LoadProfileAsync(link));
        using var cancel = new CancellationTokenSource();
        cancel.Cancel();
        try
        {
            await discovery.LoadProfileAsync(link, cancel.Token);
        }
        catch (OperationCanceledException)
        {
            return;
        }
        throw new InvalidOperationException("Cancelled discovery completed.");
    }

    private static async Task RejectAsync(Func<Task<DiscoveredRealm>> attempt, string? expectedMessage = null)
    {
        try
        {
            await attempt();
        }
        catch (InvalidDataException error)
        {
            if (expectedMessage is not null)
                CoreProbe.Equal(expectedMessage, error.Message);
            return;
        }
        throw new InvalidOperationException("Invalid discovery input produced a usable profile.");
    }

    private sealed class DocumentHandler(string authority, string profile) : HttpMessageHandler
    {
        public string? LastAddress { get; private set; }
        public string? NotFoundPath { get; set; }
        public bool InsecureRedirect { get; set; }
        public string Authority { get; set; } = authority;
        public string Profile { get; set; } = profile;

        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
        {
            var address = request.RequestUri!;
            LastAddress = address.AbsoluteUri;
            if (address.AbsolutePath == NotFoundPath)
                return Task.FromResult(new HttpResponseMessage(HttpStatusCode.NotFound));
            if (InsecureRedirect)
            {
                return Task.FromResult(new HttpResponseMessage(HttpStatusCode.Redirect)
                {
                    Headers = { Location = new Uri("http://realm.example/unsafe") }
                });
            }
            return Task.FromResult(new HttpResponseMessage(HttpStatusCode.OK)
            {
                Content = new StringContent(address.AbsolutePath == "/.well-known/actr" ? Authority : Profile, Encoding.UTF8)
            });
        }
    }
}
