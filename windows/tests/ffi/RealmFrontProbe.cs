#if ACTRIUM_RUNTIME_BINDINGS
using System.Net;
using System.Text.Json;
using Actrium.Windows;

internal static class RealmFrontProbe
{
    public static async Task RunAsync(string fixtures)
    {
        var root = Path.Combine(fixtures, Guid.NewGuid().ToString("N"));
        var endpoint = new PackageEndpoint(fixtures);
        using var http = new HttpClient(endpoint);
        try
        {
            var discovery = new ActrRealmDiscovery(root, http);
            var realm = await discovery.LoadProfileAsync(discovery.ParseAddress("actr://realm.example/echo"));
            var loader = new ActrRealmFrontLoader(root, null, http);
            using var first = await loader.OpenAsync(realm);
            CoreProbe.Equal(realm.Profile.packageType, first.Launch.ActorType);
            CoreProbe.Equal("echo", first.ServiceType.Name);
            CoreProbe.Equal(true, loader.IsCurrent(realm, first));
            loader.CommitInstalledProfile(realm, first, remember: false);
            CoreProbe.Equal(null, ReadInstalledProfile(root));
            loader.CommitInstalledProfile(realm, first, remember: true);
            CoreProbe.Equal(realm.ProfileBody, ReadInstalledProfile(root));
            await VerifyServicePlanAsync(root, realm, first);
            await ServiceEventProbe.RunAsync(root, realm, first);
            await ServiceUploadProbe.RunAsync(root, realm, first);
            await SelectedFileImageProbe.RunAsync(root);
            CoreProbe.Equal(1, endpoint.ArchiveDownloads);

            endpoint.Publisher = "publisher-next.json";
            using var warm = await loader.OpenAsync(realm);
            CoreProbe.Equal(first.PublisherIdentity, warm.PublisherIdentity);
            CoreProbe.Equal(first.Launch.Fingerprint, warm.Launch.Fingerprint);
            CoreProbe.Equal(1, endpoint.ArchiveDownloads);

            endpoint.Publisher = "profile.json";
            await RejectAsync(() => loader.OpenAsync(realm), "The Publisher profile could not be verified.");
            endpoint.Publisher = "publisher-next.json";
            await File.WriteAllTextAsync(first.Launch.ArchivePath, "bad cache");
            endpoint.ArchiveMissing = true;
            await RejectAsync(() => loader.OpenAsync(realm), "The Realm application package server returned HTTP 404.");
            endpoint.ArchiveMissing = false;
            endpoint.WrongArchive = true;
            await RejectAsync(() => loader.OpenAsync(realm), "The Front download does not match the signed Realm digest.");
            CoreProbe.Equal(3, endpoint.ArchiveDownloads);
            endpoint.WrongArchive = false;
            endpoint.Publisher = "publisher-revoked.json";
            await RejectAsync(() => loader.OpenAsync(realm));
            CoreProbe.Equal(false, loader.IsCurrent(realm, warm));
            RejectInstall(() => loader.CommitInstalledProfile(realm, warm, remember: true));
            await VerifyLocalSelectionAsync(root, fixtures, http, endpoint);
            Console.WriteLine("[ok] Realm Front download, Publisher storage identity, warm cache, digest and key revocation");
        }
        finally
        {
            if (Directory.Exists(root))
                Directory.Delete(root, recursive: true);
        }
    }

    private static string? ReadInstalledProfile(string root)
    {
        var record = Directory.GetFiles(Path.Combine(root, "actr", "trust"), "app-profile-v1-*.json").Single();
        using var json = JsonDocument.Parse(File.ReadAllText(record));
        return json.RootElement.GetProperty("InstalledProfile").GetString();
    }

    private static void RejectInstall(Action commit)
    {
        try
        {
            commit();
        }
        catch (InvalidDataException)
        {
            return;
        }
        throw new InvalidOperationException("The Realm accepted a Front whose Publisher key was revoked.");
    }

    private static async Task VerifyServicePlanAsync(string root, DiscoveredRealm realm, VerifiedRealmFront front)
    {
        var plan = await ActrRealmService.ReadPlanAsync(realm, front)
            ?? throw new InvalidOperationException("The fixture declares a Service.");
        CoreProbe.Equal("echo.Echo.Ping", plan.Routes.Single());
        plan.ValidateCall("echo.Echo.Ping", 10, 1);
        RejectServiceCall(() => plan.ValidateCall("echo.Echo.Unknown", 10, 1));
        RejectServiceCall(() => plan.ValidateCall("echo.Echo.Ping", 0, 1));
        RejectServiceCall(() => plan.ValidateCall("echo.Echo.Ping", 10, 1048577));
        RejectServiceCall(() => plan.ValidateReplyStream("ungranted"));
        RejectServiceCall(() => plan.ValidateUpload("ungranted", 1, 1, 10));
        var withStreams = plan with { ReplyStreamsAllowed = true, UploadsAllowed = true };
        withStreams.ValidateReplyStream("probe_stream-1");
        withStreams.ValidateUpload("probe_stream-1", 7 * 1024 * 1024, 65_535, 10);
        withStreams.ValidateUpload("probe_stream-1", 16 * 1024 * 1024, 65_535, 10, referenced: true);
        RejectServiceCall(() => withStreams.ValidateReplyStream("outside/path"));
        RejectServiceCall(() => withStreams.ValidateUpload("probe_stream-1", 7 * 1024 * 1024 + 1, 1, 10));
        var path = Path.Combine(root, "probe-service.toml");
        await File.WriteAllTextAsync(path, plan.BuildConfiguration(root));
        var parsed = uniffi.actr.ActrMethods.ReadRealmRuntimeConfiguration(path);
        CoreProbe.Equal(realm.Profile.realmName, parsed.Realm);
        CoreProbe.Equal(realm.Profile.issuerUrl, parsed.Issuer);
        CoreProbe.Equal<ActrRealmServicePlan?>(null, await ActrRealmService.ReadPlanAsync(realm,
            front with { Launch = front.Launch with { CapabilityManifest = null } }));
        Console.WriteLine("[ok] Service session metadata, verified endpoints and declared RPC limits");
    }

    private static void RejectServiceCall(Action call)
    {
        try
        {
            call();
        }
        catch (InvalidDataException)
        {
            return;
        }
        throw new InvalidOperationException("An out-of-scope service call passed validation.");
    }

    private static async Task VerifyLocalSelectionAsync(string root, string fixtures, HttpClient http, PackageEndpoint endpoint)
    {
        var state = Path.Combine(root, "local-selection");
        endpoint.Profile = "profile-local.json";
        endpoint.Publisher = "publisher.json";
        var discovery = new ActrRealmDiscovery(state, http);
        var realm = await discovery.LoadProfileAsync(discovery.ParseAddress("actr://realm.example/echo"));
        var loader = new ActrRealmFrontLoader(state, null, http);
        await RejectAsync(() => loader.OpenAsync(realm));
        var file = Path.Combine(state, "approved.actr");
        File.Copy(Path.Combine(fixtures, "echo-front.zip"), file);
        var downloads = endpoint.ArchiveDownloads;
        using var local = await loader.OpenAsync(realm, file);
        CoreProbe.Equal(true, local.LocalPolicy?.allowRebuild);
        CoreProbe.Equal(downloads, endpoint.ArchiveDownloads);
        endpoint.Publisher = "publisher-next.json";
        await RejectAsync(() => loader.OpenAsync(realm, file));
        CoreProbe.Equal(false, loader.IsCurrent(realm, local));
        Console.WriteLine("[ok] local Realm Front file grant and active rebuild key requirement");
    }

    private static async Task RejectAsync(Func<Task<VerifiedRealmFront>> open, string? expectedMessage = null)
    {
        try
        {
            using var unexpected = await open();
        }
        catch (Exception error) when (error is InvalidDataException or ActrOpenException)
        {
            if (expectedMessage is not null)
                CoreProbe.Equal(expectedMessage, error.Message);
            return;
        }
        throw new InvalidOperationException("An unauthorized Realm Front produced a launch description.");
    }

    private sealed class PackageEndpoint(string fixtures) : HttpMessageHandler
    {
        public string Publisher { get; set; } = "publisher.json";
        public string Profile { get; set; } = "profile.json";
        public int ArchiveDownloads { get; private set; }
        public bool ArchiveMissing { get; set; }
        public bool WrongArchive { get; set; }

        protected override async Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
        {
            var archive = request.RequestUri!.AbsolutePath == "/echo-front.actr";
            var name = request.RequestUri.Host == "realm.example"
                ? request.RequestUri.AbsolutePath == "/.well-known/actr" ? "authority.json" : Profile
                : archive ? "echo-front.zip" : Publisher;
            if (archive)
                ArchiveDownloads++;
            if (archive && ArchiveMissing)
                return new HttpResponseMessage(HttpStatusCode.NotFound);
            var bytes = archive && WrongArchive
                ? "wrong archive"u8.ToArray()
                : await File.ReadAllBytesAsync(Path.Combine(fixtures, name), cancellationToken);
            return new HttpResponseMessage(HttpStatusCode.OK) { Content = new ByteArrayContent(bytes) };
        }
    }
}
#endif
