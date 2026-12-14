# ISH — Isolated State Harness

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-orange.svg)](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-core)
[![Python](https://img.shields.io/badge/Python-3.11%2B-blue.svg)](https://github.com/ish-harness/ish-harness/tree/main/sdks/python)
[![TypeScript](https://img.shields.io/badge/TypeScript-Node_22%2B-blue.svg)](https://github.com/ish-harness/ish-harness/tree/main/sdks/typescript)
[![Go](https://img.shields.io/badge/Go-1.26%2B-00ADD8.svg)](https://github.com/ish-harness/ish-harness/tree/main/sdks/go)
[![C%23](https://img.shields.io/badge/C%23-.NET_10%2B-purple.svg)](https://github.com/ish-harness/ish-harness/tree/main/sdks/csharp)
[![Java](https://img.shields.io/badge/Java-JDK_25%2B-red.svg)](https://github.com/ish-harness/ish-harness/tree/main/sdks/java)

[![PyPI downloads/month](https://api.pepy.tech/badge/ish-harness/month)](https://pepy.tech/projects/ish-harness?timeRange=threeMonths&category=version&includeCIDownloads=true&granularity=daily&viewType=line&versions=Total%2C0.*)
[![npm downloads/month](https://img.shields.io/npm/dm/ish-harness)](https://www.npmjs.com/package/ish-harness)
[![Recent crates.io downloads](https://img.shields.io/crates/dr/ish-harness)](https://crates.io/crates/ish-harness)
[![NuGet downloads](https://img.shields.io/nuget/dt/Ish.Harness)](https://www.nuget.org/packages/Ish.Harness)

**ISH (Isolated State Harness)** is a Rust-powered runtime for building tool-using AI agents and durable workflows. It exposes the same portable runtime through SDKs for Rust, Python, TypeScript, Go, C#, and Java.

The shared Rust workspace provides execution and state operations. The six language SDKs expose those operations through typed APIs and host-runtime adapters.

## Install

| Language | Package | Install |
| --- | --- | --- |
| Rust | [`ish-harness`](https://crates.io/crates/ish-harness) on crates.io | `cargo add ish-harness` |
| Python | [`ish-harness`](https://pypi.org/project/ish-harness/) on PyPI (import `ish`) | `pip install ish-harness` |
| TypeScript | [`ish-harness`](https://www.npmjs.com/package/ish-harness) on npm | `npm install ish-harness` |
| Go | module `github.com/ish-harness/ish-harness/sdks/go` (package `ish`) | `go get github.com/ish-harness/ish-harness/sdks/go` |
| C# | [`Ish.Harness`](https://www.nuget.org/packages/Ish.Harness) on NuGet | `dotnet add package Ish.Harness` |
| Java | `io.github.ish-harness:ish-harness` on Maven Central | add the Maven dependency |

Minimum versions: Rust 1.97, Python 3.11, Node.js 22, Go 1.26 (with `cgo`), .NET 10, and JDK 25.

Every SDK calls the Rust core through the native library `libish_core`:

- The PyPI, npm, NuGet, and Maven packages include it for Linux x86-64, Linux ARM64, macOS ARM64, and Windows x86-64.
- The Go SDK loads a library you build (`cargo build -p ish-core --release`) or point to with `ISH_NATIVE_LIBRARY`.
- On other platforms, [build from source](#building-from-source).

See the [SDK installation guide](https://ish-harness.github.io/docs/getting-started/sdks) for package coordinates and native-library requirements.

## Quickstart

Build or install the SDK for your language, configure `OPENAI_API_KEY`, and create an agent. The examples below use the same model and prompt.

### Rust

```rust
use ish_harness::{AgentHandlers, AgentRunRequest, Client, ClientOptions, Error, ModelConfig};

fn main() -> Result<(), Error> {
    let client = Client::open(ClientOptions::default())?;
    let request = AgentRunRequest {
        agent_name: Some("assistant".into()),
        model: Some(ModelConfig::from_name("gpt-4o-mini")),
        system_prompt: Some("Answer clearly and briefly.".into()),
        user_prompt: Some("Explain a Rust ownership rule in one sentence.".into()),
        ..Default::default()
    };
    let response = client.agent_run(request, AgentHandlers::default(), None)?;
    println!("{}", response.content);
    client.close()
}
```

### Python

```python
import asyncio

from ish import AgentHandlers, AgentRunRequest, Client, ClientOptions, ModelConfig

async def main():
    client = await Client.open_async(ClientOptions())
    request = AgentRunRequest(
        agent_name="assistant",
        model=ModelConfig(provider="openai_chat", name="gpt-4o-mini"),
        system_prompt="Answer clearly and briefly.",
        user_prompt="Explain a Rust ownership rule in one sentence.",
    )
    response = await client.agent_run_async(request, AgentHandlers())
    print(response.content)
    await client.close_async()

asyncio.run(main())
```

### TypeScript

```typescript
import { Client } from "ish-harness";

const client = Client.open({});
const result = await client.agentRunAsync({
  agent_name: "assistant",
  model: { provider: "openai_chat", name: "gpt-4o-mini" },
  instructions: "Answer clearly and briefly.",
  user_prompt: "Explain a Rust ownership rule in one sentence.",
}, { tools: [], workflows: [], hostSubagents: [], hostPersistence: {} });
console.log(result.content);
client.close();
```

### Go

```go
import (
    "context"
    "fmt"
    "log"

    "github.com/ish-harness/ish-harness/sdks/go/ish"
)

client, err := ish.OpenClient(ish.ClientOptions{})
if err != nil { log.Fatal(err) }
defer client.Close()

system, prompt := "Answer clearly and briefly.", "Explain a Rust ownership rule in one sentence."
model := ish.ModelConfigFromName("gpt-4o-mini")
result, err := client.AgentRun(context.Background(), ish.AgentRunRequest{Model: &model, SystemPrompt: &system, UserPrompt: &prompt}, ish.AgentHandlers{})
if err != nil { log.Fatal(err) }
fmt.Println(result.Content)
```

### C#

```csharp
using System;
using Ish.Harness;

using var client = Client.Open(new ClientOptions());
var result = client.AgentRun(new AgentRunRequest
{
    Model = ModelConfig.FromName("gpt-4o-mini"),
    SystemPrompt = "Answer clearly and briefly.",
    UserPrompt = "Explain a Rust ownership rule in one sentence."
}, new AgentHandlers());
Console.WriteLine(result.Content);
```

### Java

```java
import io.github.ishharness.AgentHandlers;
import io.github.ishharness.AgentRunRequest;
import io.github.ishharness.Client;
import io.github.ishharness.ClientOptions;
import io.github.ishharness.ModelConfig;
import java.util.Map;
import java.util.Optional;

try (Client ish = Client.open(new ClientOptions())) {
  ModelConfig model = new ModelConfig(
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // connectTimeout, retryBackoffBase, retryBackoffMax, sseMaxLineBytes
      Optional.empty(), // provider
      Optional.of("gpt-4o-mini"), // name
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // baseUrl, apiKey, temperature, retryAttempts
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // promptCostPerMillionTokens, completionCostPerMillionTokens, cachedPromptCostPerMillionTokens, cacheWriteCostPerMillionTokens
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // anthropicPromptCaching, extraHeaders, extraBody, streamOptionsIncludeUsage
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // costRateProvenance, providers, maxOutputTokens, reasoningEffort
      Optional.empty(), Optional.empty(), Map.of() // timeout, store, extra
  );
  AgentRunRequest request = new AgentRunRequest(
      Optional.empty(), Optional.empty(), // circuitBreakerThreshold, lifecycleObservers
      Optional.of(model), // model
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // reasoningEffort, tools, workflows, maxTurns
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // agentName, preset, sovereign, speculativeDraftModel
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // speculativeGate, subagents, maxDepth, passByReference
      Optional.empty(), // traceId
      Optional.of("Answer clearly and briefly."), // systemPrompt
      Optional.of("Explain a Rust ownership rule in one sentence."), // userPrompt
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // history, approvedActions, timeout, maxCostUsd
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // costRateProvenance, promptCostPerMillionTokens, completionCostPerMillionTokens, cachedPromptCostPerMillionTokens
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // cacheWriteCostPerMillionTokens, maxTotalTokens, structuredOutputSchema, structuredOutputRetries
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // onBudgetExceeded, toolErrors, autoVirtualize, virtualizeThreshold
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextOffload, tombstoneObservations, tombstoneThreshold, contextCompaction
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // compactionTurnThreshold, enableCircuitBreaker, skipRustDeref, resolveSourceDataInRust
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // sanitizeLiteralArguments, maxUnfoldedCalls, knownSecrets, expectedArtifacts
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // artifactBarrier, maxArtifactRetries, initialSourceData, inheritedSourceData
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // workerId, guardrails, blobTableHandle, objectTableHandle
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // persistenceHandle, sessionId, hostPersistence, dataPolicyHandle
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // secretMaskerHandle, dataPlanePolicy, checkpointRunId, resumeCheckpoint
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // executionFingerprint, traceContext, contextWindowTokens, skillCatalogHandle
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // instructions, hostSubagents, registeredTools, delegation
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextHandle, contextKeys, contextStorageDir, contextDefaultKey
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // maxActiveSkills, maxSkillPromptItems, catalogFormat, streamHandle
      Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextTools, contextHostEntries, contextProjections, contextPrompt
      Optional.empty(), Optional.empty(), Map.of() // skillPrompt, hostWarnings, extra
  );
  var response = ish.agentRun(request, new AgentHandlers(), null);
  System.out.println(response.content());
}
```

## SDK documentation

- [SDK guide](https://github.com/ish-harness/ish-harness/blob/main/sdks/README.md): shared runtime contract, durable state, and platform builds.
- Per-language READMEs: [Python](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/README.md), [TypeScript](https://github.com/ish-harness/ish-harness/blob/main/sdks/typescript/README.md), [Go](https://github.com/ish-harness/ish-harness/blob/main/sdks/go/README.md), [C#](https://github.com/ish-harness/ish-harness/blob/main/sdks/csharp/README.md), and [Java](https://github.com/ish-harness/ish-harness/blob/main/sdks/java/README.md).
- [C ABI README](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md): the header, operation manifest, and loading examples.
- [Documentation site](https://ish-harness.github.io/): setup, agents, memory, context, workflows, and integrations.

## Core capabilities

- **Agents and tools:** shared run loop, model providers, host callbacks, cancellation, lifecycle hooks, subagents, typed output, evaluation, and streaming.
- **Virtual Data Plane and Blackboard:** persistent or in-memory context, documents, bounded retrieval, blob/object handles, scratchpads, and shared agent tools.
- **Sandboxed filesystem and permissions:** rooted filesystem tools, deterministic `eval_code` via `sandbox.eval_expression`, process/WASI execution, and Rust-owned permission checks.
- **Durable workflows and approvals:** replayable steps, SQLite-backed snapshots, approval/resume, execution claims, checkpoints, and reconciliation APIs. Deterministic pipelines use the separate, unified `DurableWorkflow` primitive; model-driven agents are not forced into a fixed workflow.
- **Protocols:** MCP, ACP, A2A, and AG-UI protocol helpers and transport adapters.
- **Control Plane:** the optional `ish-server` HTTP/SSE daemon provides operational APIs, metrics, authentication, and SQLite inspection commands.

## What is included

### Runtime

- **Compiled Rust execution kernel** (`ish-core` and the Rust workspace) for agent runs, model and tool dispatch, lifecycle, policy, and protocols.
- **Virtual Data Plane** for context and shared data, including `ContextStore`, Blackboard actions, and `$BLOB:`, `$DATA:`, and `$SOURCE_DATA` references. Large values can stay outside the model transcript.
- **Durable agent state:** persist session conversation history with a stable session ID. Opt into namespaced durable `ContextStore` working state or cross-session `MemoryStore`, using the same SQLite or `StorageConnector` persistence backend.
- **Embedded SQLite WAL durability** for traces, spans, approvals, workflows, checkpoints, and persistence-backed state.
- **Optional `ish-server` Control Plane:** an HTTP/SSE service and SQLite inspection CLI. Every SDK can also start it in-process through `ControlPlaneServer`. SDK applications run without the server.

### Versioned C ABI and generated SDKs

The C ABI is at version 3.0, with 473 registered operations and 473 published request schemas. The SDKs are generated by [`sdks/generator/generate.py`](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/generate.py) from specs the Rust core publishes.

| SDK | Binding to `libish_core` | Generated |
| --- | --- | --- |
| Rust | native crate | not applicable |
| Python | `ctypes` kernel | public layer generated; no PyO3 |
| TypeScript | `koffi` kernel | sources generated; no Node-API |
| Go | `cgo` | everything except a small kernel |
| C# | P/Invoke | everything except a small kernel |
| Java | Foreign Function & Memory API | everything except a small kernel |

### Conformance

- The [conformance suite](https://github.com/ish-harness/ish-harness/blob/main/sdks/conformance/README.md) declares 172 cases, or 1019 case-and-SDK pairs; five cases run on a subset of the SDKs.
- The Python and TypeScript API inventory contains 2,396 declarations with zero unmapped items. Go, C#, and Java are checked by [`sdks/generator/check_generated.py`](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/check_generated.py).
- The Rust inventory maps 2,438 declarations across 12 crates.
- The [conformance guide](https://github.com/ish-harness/ish-harness/blob/main/sdks/conformance/README.md) describes the checked contracts and limits.
- Benchmark methodology and reports are maintained in the [ISH benchmarks repository](https://github.com/ish-harness/ish-benchmarks).

## Rust headless task runner

The `ish` binary runs one task through the Rust agent API. It is separate from `ish-server`, which serves the Control Plane and its SQLite inspection APIs. It ships in the `ish-cli` crate. Install it with `cargo install ish-cli` (or `cargo install --path crates/ish-cli` from a source checkout) and run:

```bash
ish run \
  --model gpt-4o-mini --workspace . --mode readonly \
  --task "Summarize the project's main components"
```

### Configuration

- Set `OPENAI_API_KEY` first. `OPENAI_BASE_URL` can point to an OpenAI-compatible endpoint.
- Select the model with `ISH_MODEL`, `OPENAI_MODEL`, or `AZURE_AI_MODEL`; `--model` overrides those defaults.
- `--task-file PATH` reads the task from a file; `--task-file -` reads it from standard input.

### Modes

| Mode | Tools |
| --- | --- |
| `readonly` (default) | file-reading and expression-evaluation tools only |
| `auto` | also file changes and host-shell execution |

There is no interactive approval mode. Use `readonly`, or call the SDK directly when approval callbacks are required.

### Security boundary

- The workspace path roots the filesystem tools and sets the shell working directory. It does not isolate shell access to host files.
- Shell children receive only a small environment allowlist rather than inheriting application variables.
- This reduces ambient credential exposure but is not a complete secret boundary: the host shell can still inspect host files and other host resources.

This is a focused single-task runner, not an interactive coding application or a general-purpose replacement for the SDK.

## Control Plane (`ish-server`)

### Run the server

Run the optional server from a source checkout:

```bash
export ISH_ADMIN_API_KEY="replace-with-a-strong-secret"
cargo run -p ish-server --release -- serve --host 127.0.0.1 --port 8080 --db ./data/ish.sqlite3
```

- `serve` serves the Control Plane API.
- `ish-server logs`, `inspect`, `workflows`, `inspect-workflow`, and `memories` provide SQLite inspection.
- `--ui-dir DIR` or `ISH_STUDIO_UI_DIR` serves an optional static asset directory at `/`. The server works headlessly without it.

See the [Control Plane guide](https://ish-harness.github.io/docs/integrations/control-plane).

### Run it in-process from an SDK

The same control plane is built into `libish_core` (the default-on `server` cargo feature of `ish-core`). An SDK application can run it in-process on Rust-owned threads without building the binary.

- Operations: `control_plane.start`, `control_plane.status`, and `control_plane.stop`, wrapped by the generated `ControlPlaneServer` facade in every SDK.
- Admin key: at least 32 characters. Pass `admin_api_key` or set `ISH_ADMIN_API_KEY`. With neither, Rust generates a random 64-character key for this server and returns it (`admin_api_key` in the start response; the facade's `admin_api_key` / `adminApiKey` / `AdminApiKey`).
- Port 0 binds a free port; the facade reports the bound `url` and `address`.
- A library built with `--no-default-features` keeps the operations and fails them with code `feature_disabled`.

#### Python

```python
import ish

client = ish.Client.open(ish.ClientOptions())
server = ish.ControlPlaneServer.create(client, ish.ControlPlaneStartRequest(port=0, database_path="control.sqlite3"))
print(server.url, server.status(ish.ControlPlaneStatusRequest()).running)
server.close()
client.close()
```

#### TypeScript

```typescript
import { Client, ControlPlaneServer } from "ish-harness";

const client = Client.open({});
const server = ControlPlaneServer.create(client, { port: 0, database_path: "control.sqlite3" });
console.log(server.url, server.status({}).running);
server.close();
client.close();
```

#### Go

`client` comes from `ish.OpenClient`:

```go
port := int64(0)
server, err := ish.CreateControlPlaneServer(client, ish.ControlPlaneStartRequest{Port: &port})
if err != nil {
	panic(err)
}
defer server.Close()
status, err := server.Status(ish.ControlPlaneStatusRequest{})
if err != nil {
	panic(err)
}
fmt.Println(server.Url(), status.Running, status.UptimeSeconds)
```

#### C#

```csharp
using Ish.Harness;

using var ish = Client.Open(new ClientOptions());
using var server = ControlPlaneServer.Create(ish, new ControlPlaneStartRequest { Port = 0 });
Console.WriteLine($"{server.Url} running={server.Status(new ControlPlaneStatusRequest()).Running}");
```

#### Java

```java
try (Client ish = Client.open(new ClientOptions());
     ControlPlaneServer server = ControlPlaneServer.create(ish, new ControlPlaneStartRequest(Optional.empty(), Optional.of(0L), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty()))) {
    System.out.println(server.url() + " running=" + server.status(new ControlPlaneStatusRequest()).running());
}
```

## Building from source

Run these steps from the repository root.

1. Build the Rust workspace and the native C ABI library:

   ```bash
   cargo build --workspace --release --locked
   ```

2. Point the SDKs at the library. Every SDK loads it over the C ABI (Python via ctypes, TypeScript via koffi, Go via cgo, C# via P/Invoke, Java via FFM). Use `libish_core.so` on Linux and `ish_core.dll` on Windows:

   ```bash
   export ISH_NATIVE_LIBRARY="$PWD/target/release/libish_core.dylib"
   ```

3. Build or test the SDKs you need:

   ```bash
   # Python SDK (pure Python; no native build step)
   uv sync --locked --directory sdks/python --extra dev

   # TypeScript SDK (build:native builds ish-core and copies it into native/<platform>/)
   (cd sdks/typescript && npm ci && npm run build && npm run build:native)

   # Go SDK checks
   (cd sdks/go && go test ./...)

   # C# SDK build
   dotnet build sdks/csharp/Ish.Harness.csproj

   # Java SDK tests
   mvn -f sdks/java/pom.xml test
   ```

4. Run the six-SDK differential conformance suite:

   ```bash
   python3 sdks/conformance/run.py --sdk all --require-complete --require-surface-complete
   ```

## Examples and related projects

- [ISH examples](https://github.com/ish-harness/ish-examples): runnable projects for all six SDKs. See its README for the example index and setup instructions.
- [ISH Code](https://github.com/ish-harness/ish-code): the standalone Rust coding-agent CLI built on this runtime.
- [ISH documentation](https://ish-harness.github.io/): setup, agents, memory, context, workflows, and integrations.
- [ISH benchmarks](https://github.com/ish-harness/ish-benchmarks): benchmark methodology, suites, and saved results.

## About the name

The name draws inspiration from the classical Sanskrit root **_īś_** (**ईश्**), meaning **“to govern, command, or master”**. It reflects sovereign authority and precise execution control over LLMs, tools, subagents, and environments, without forcing model-driven agents into a fixed workflow.

## Cite ISH

If you use ISH in research, please cite the relevant work:

- Mashetty, H. (2026). [*ish: Decoupling Data-Plane Transport from Control-Plane Execution in Autonomous LLM Agent Harnesses*](https://doi.org/10.5281/zenodo.24489156). Zenodo.
- Mashetty, H. (2026). [*Comparing Multi-Agent Coordination Channels Under a Shared Execution Contract*](https://doi.org/10.5281/zenodo.24489308). Zenodo.

## License

Apache License 2.0. See [LICENSE](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).
