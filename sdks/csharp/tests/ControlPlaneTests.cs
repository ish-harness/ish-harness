namespace Ish.Harness.Tests;

/// <summary>The ish-server control plane started through the generated ControlPlaneServer facade.</summary>
public static class ControlPlaneTests
{
    private const string AdminKey = "csharp-sdk-control-plane-admin-key-00001";

    [Test]
    public static void ControlPlaneServerStartsOnAFreePortAndStops()
    {
        using var client = new IshClient();
        using var temp = Check.Temp();
        var server = new ControlPlaneServer(client, new ControlPlaneStartRequest { Port = 0, Workspace = temp.Path, AdminApiKey = AdminKey });
        var status = server.Status();
        Check.That(status.Running, "control plane not running");
        Check.That(status.Port > 0, "port not bound");
        Check.Equal(server.Url, status.Url, "url");
        Check.Equal(server.Address, status.Address, "address");
        Check.Equal(server.Handle, status.Handle, "handle");
        using (var http = new HttpClient())
        {
            var request = new HttpRequestMessage(HttpMethod.Get, server.Url + "/");
            request.Headers.Add("Accept", "application/json");
            var response = http.Send(request);
            Check.Equal(200, (int)response.StatusCode, "health status");
        }
        server.Dispose();
        Check.Throws<IshException>(() => server.Status(), "status after stop");
        var again = client.ControlPlaneStop(new ControlPlaneStopRequest { Handle = server.Handle });
        Check.That(!again.Stopped && !again.Drained, "second stop reported a stop");
    }

    [Test]
    public static void ControlPlaneServerRejectsAnInvalidPort()
    {
        using var client = new IshClient();
        var error = Check.Throws<IshException>(
            () => new ControlPlaneServer(client, new ControlPlaneStartRequest { Port = 70000, AdminApiKey = AdminKey }),
            "invalid port");
        Check.Equal("invalid_argument", error.Code, "error code");
    }

    [Test]
    public static void ControlPlaneServerWithoutAKeyGetsAGeneratedOne()
    {
        if (Environment.GetEnvironmentVariable("ISH_ADMIN_API_KEY") is not null) return; // Rust would use it.
        using var client = new IshClient();
        using var temp = Check.Temp();
        using (var server = new ControlPlaneServer(client, new ControlPlaneStartRequest { Port = 0, Workspace = temp.Path }))
        {
            Check.Equal(64, server.AdminApiKey?.Length ?? 0, "generated key length");
            using var http = new HttpClient();
            var request = new HttpRequestMessage(HttpMethod.Get, server.Url + "/api/status");
            request.Headers.Add("Authorization", "Bearer " + server.AdminApiKey);
            Check.Equal(200, (int)http.Send(request).StatusCode, "status with the generated key");
        }
        using var explicitKey = new ControlPlaneServer(client, new ControlPlaneStartRequest { Port = 0, Workspace = temp.Path, DatabasePath = "b.sqlite3", AdminApiKey = AdminKey });
        Check.That(explicitKey.AdminApiKey is null, "an explicit key was echoed back");
    }
}
