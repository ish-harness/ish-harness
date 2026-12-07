# `Ish.Harness.AspNetCore`

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![.NET](https://img.shields.io/badge/.NET-10.0-purple.svg)](https://dotnet.microsoft.com/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Optional ASP.NET Core Kestrel transport adapter for [`Ish.Harness`](https://www.nuget.org/packages/Ish.Harness). Exposes `AgentHttpServer` with Rust-validated bind, bearer-token, body-size, and route policies.

## Installation

```bash
dotnet add package Ish.Harness.AspNetCore
```

Requires **.NET 10** and the `Microsoft.AspNetCore.App` shared framework. Declares `Ish.Harness` as a dependency.

## Quickstart

```csharp
using Ish.Harness;
using Ish.Harness.AspNetCore;

using var client = new IshClient();
var server = new AgentHttpServer(client, adapter, host: "127.0.0.1", port: 8000);
var address = await server.StartAsync();
// Connect clients to `address`
await server.StopAsync();
```

## Documentation & License

- [Documentation](https://ish-harness.github.io/)
- [Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/csharp)
- [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
