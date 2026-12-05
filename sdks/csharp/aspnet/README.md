# Ish.Harness.AspNetCore

Optional ASP.NET Core HTTP transport adapter for the base `Ish.Harness` .NET SDK. The
base SDK remains usable without the ASP.NET Core shared framework.

`AgentHttpServer` uses Rust-owned operations for bind validation, bearer-token
and body-size checks, and route planning. `HttpAgentAdapter` supplies the
host-language callbacks for run, stream, event, and approval handling.
Rust supplies omitted bind/request policy values. The adapter applies Rust's
response and stream plans to Kestrel; callback and transport failures propagate
through the host runtime without SDK-selected HTTP error responses.

```csharp
var server = new AgentHttpServer(client, adapter, host: "127.0.0.1", port: 8000);
var address = await server.StartAsync();
// Use address to connect clients.
await server.StopAsync();
```

Applications using this package must include the `Microsoft.AspNetCore.App`
shared framework. The NuGet package declares `Ish.Harness` as its base SDK
dependency.
