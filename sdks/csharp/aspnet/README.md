# Ish.Harness.AspNetCore

Optional ASP.NET Core HTTP transport adapter for the base `Ish.Harness` .NET SDK. The
base SDK remains usable without the ASP.NET Core shared framework.

`AgentHttpServer` uses Rust-owned operations for bind validation, bearer-token
and body-size checks, and route planning. `HttpAgentAdapter` supplies the
host-language callbacks for run, stream, event, and approval handling.
`requestTimeout` defaults to 15 seconds (minimum 100 ms); an incomplete body
receives HTTP 408.

```csharp
var server = new AgentHttpServer(client, adapter, host: "127.0.0.1", port: 8000);
var address = await server.StartAsync();
// Use address to connect clients.
await server.StopAsync();
```

Applications using this package must include the `Microsoft.AspNetCore.App`
shared framework. The NuGet package declares `Ish.Harness` as its base SDK
dependency.
