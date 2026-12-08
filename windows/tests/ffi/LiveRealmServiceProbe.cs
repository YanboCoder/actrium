#if ACTRIUM_RUNTIME_BINDINGS
using System.Text.Json;
using Actrium.Windows;

internal static class LiveRealmServiceProbe
{
    private const string EchoRoute = "echo.EchoService.Echo";
    private const string CancelStreamRoute = "actrium.responses.v1.ResponsesService.CancelStream";

    public static async Task RunIfRequestedAsync(string fixtures)
    {
        var address = Environment.GetEnvironmentVariable("ACTRIUM_WINDOWS_TEST_REALM");
        if (string.IsNullOrWhiteSpace(address))
            return;
        var root = Path.Combine(fixtures, "live-realms");
        using var deadline = new CancellationTokenSource(TimeSpan.FromMinutes(3));
        var discovery = new ActrRealmDiscovery(root);
        var parsed = discovery.ParseAddress(address);
        var realm = await discovery.LoadProfileAsync(parsed, deadline.Token);
        if (Environment.GetEnvironmentVariable("ACTRIUM_WINDOWS_TEST_INVITE_STDIN") == "1")
        {
            Console.WriteLine("Waiting for a Realm invite on standard input.");
            var invite = await ReadInviteAsync(deadline.Token);
            parsed = discovery.ParseAddress(address + "?args=" + Uri.EscapeDataString(JsonSerializer.Serialize(new { invite })));
        }
        await new ActrRealmAdmission(root).AdmitAsync(parsed, realm, deadline.Token);
        Console.WriteLine("[ok] live Realm device admission");
        using var front = await new ActrRealmFrontLoader(root).OpenAsync(realm, cancellation: deadline.Token);
        Console.WriteLine($"[ok] live Front verified: {front.Launch.ActorType}");
        var plan = await ActrRealmService.ReadPlanAsync(realm, front, deadline.Token);
        if (plan is null)
            return;

        await using var service = await ActrRealmService.StartAsync(root, plan, deadline.Token);
        Console.WriteLine($"[ok] live Service peer ready: {realm.Profile.serviceType}");
        if (plan.ReplyStreamsAllowed)
        {
            var streamId = $"actrium-windows-probe-{Guid.NewGuid():N}";
            _ = await service.RegisterReplyStreamAsync(streamId, deadline.Token);
            await service.UnregisterReplyStreamAsync(streamId, deadline.Token);
            Console.WriteLine("[ok] live Service reply stream registration and teardown");
        }
        if (plan.Routes.Contains(EchoRoute))
        {
            byte[] request = [0x0a, 5, .. "hello"u8];
            var response = await service.CallAsync(EchoRoute, request, 10_000, deadline.Token);
            byte[] expected = [0x0a, 11, .. "Echo: hello"u8];
            if (!response.AsSpan().StartsWith(expected))
                throw new InvalidDataException("The Echo Service returned an unexpected reply.");
            Console.WriteLine("[ok] live Echo Service replied over the Windows Front session");
        }
        else if (plan.Routes.Contains(CancelStreamRoute))
        {
            // A fresh ID has no live stream or generation to cancel.
            var id = System.Text.Encoding.UTF8.GetBytes($"actrium-windows-probe-{Guid.NewGuid():N}");
            byte[] request = [0x0a, (byte)id.Length, .. id];
            var response = await service.CallAsync(CancelStreamRoute, request, 10_000, deadline.Token);
            if (response.Length != 0 && !response.AsSpan().SequenceEqual(new byte[] { 0x08, 0 }))
                throw new InvalidDataException("The Service returned an unexpected cancellation result.");
            Console.WriteLine("[ok] live Responses Service confirmed the probe stream did not exist");
        }
    }

    private static async Task<string> ReadInviteAsync(CancellationToken cancellation)
    {
        if (Console.IsInputRedirected)
        {
            return await Console.In.ReadLineAsync(cancellation)
                ?? throw new InvalidDataException("A Realm invite was expected on standard input.");
        }

        var invite = new System.Text.StringBuilder();
        while (true)
        {
            cancellation.ThrowIfCancellationRequested();
            if (!Console.KeyAvailable)
            {
                await Task.Delay(50, cancellation);
                continue;
            }
            var key = Console.ReadKey(intercept: true);
            if (key.Key == ConsoleKey.Enter)
                return invite.ToString();
            if (key.KeyChar != '\0')
                invite.Append(key.KeyChar);
        }
    }
}
#endif
