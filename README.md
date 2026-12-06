# ISH — Isolated State Harness

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-orange.svg)](crates/ish-core/)
[![Python](https://img.shields.io/badge/Python-3.11%2B-blue.svg)](sdks/python/)
[![TypeScript](https://img.shields.io/badge/TypeScript-Node_22%2B-blue.svg)](sdks/typescript/)
[![Go](https://img.shields.io/badge/Go-1.26%2B-00ADD8.svg)](sdks/go/)
[![C%23](https://img.shields.io/badge/C%23-.NET_10%2B-purple.svg)](sdks/csharp/)
[![Java](https://img.shields.io/badge/Java-JDK_25%2B-red.svg)](sdks/java/)
[![PyPI downloads/month](https://api.pepy.tech/badge/ish-harness/month)](https://pepy.tech/projects/ish-harness?timeRange=threeMonths&category=version&includeCIDownloads=true&granularity=daily&viewType=line&versions=Total%2C0.*)
[![npm downloads/month](https://img.shields.io/npm/dm/ish-harness)](https://www.npmjs.com/package/ish-harness)
[![Recent crates.io downloads](https://img.shields.io/crates/dr/ish-harness)](https://crates.io/crates/ish-harness)
[![NuGet downloads](https://img.shields.io/nuget/dt/Ish.Harness)](https://www.nuget.org/packages/Ish.Harness)

**ISH (Isolated State Harness)** is a Rust-powered runtime for building tool-using AI agents and durable workflows. It exposes the same portable runtime through SDKs for Rust, Python, TypeScript, Go, C#, and Java.

The name draws inspiration from the classical Sanskrit root **_īś_** (**ईश्**), meaning **“to govern, command, or master”** — reflecting sovereign authority and precise execution control over LLMs, tools, subagents, and environments without forcing model-driven agents into a fixed workflow. Deterministic pipelines are available through the separate, unified `DurableWorkflow` primitive.

The shared Rust workspace provides execution and state operations. Six language SDKs expose those operations through typed APIs and host-runtime adapters.

## Cite ISH

If you use ISH in research, please cite the relevant work:

- Mashetty, H. (2026). [*ish: Decoupling Data-Plane Transport from Control-Plane Execution in Autonomous LLM Agent Harnesses*](https://doi.org/10.5281/zenodo.24489156). Zenodo.
- Mashetty, H. (2026). [*Comparing Multi-Agent Coordination Channels Under a Shared Execution Contract*](https://doi.org/10.5281/zenodo.24489308). Zenodo.

## What is included

- **Compiled Rust execution kernel** (`ish-core` and the Rust workspace) for agent runs, model and tool dispatch, lifecycle, policy, and protocols.
- **Virtual Data Plane** for context and shared data, including `ContextStore`, Blackboard actions, and `$BLOB:`, `$DATA:`, and `$SOURCE_DATA` references. Large values can stay outside the model transcript.
- **Durable agent state**: persist session conversation history with a stable session ID, and opt into namespaced durable `ContextStore` working state or cross-session `MemoryStore` using the same SQLite or `StorageConnector` persistence backend.
- **Embedded SQLite WAL durability** for traces, spans, approvals, workflows, checkpoints, and persistence-backed state.
- **Versioned C ABI**: ABI 1.100, 372 registered operations, and 219 published request schemas.
- **Six SDKs connected to the Rust core**: Rust, Python, TypeScript, Go, C#, and Java. The [conformance suite](sdks/conformance/README.md) has 150 cases (900 case-and-SDK pairs). The SDK API inventory contains 5,976 declarations with zero unmapped items; the Rust inventory contains 2,334 declarations across 13 crates.
- **Optional `ish-server` Control Plane**: HTTP/SSE service and SQLite inspection CLI. SDK applications run without the server.

## Quickstart

Build or install the SDK for your language, configure `OPENAI_API_KEY`, and create an agent. The examples below use the same model and prompt.
See the [SDK installation guide](https://ish-harness.github.io/docs/getting-started/sdks) for package coordinates and native-library requirements.

### Rust

```rust
use std::{env, io, sync::Arc};
use ish_harness::{Agent, OpenAIModel};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = OpenAIModel::new(
        "gpt-4o-mini".into(), "https://api.openai.com/v1".into(),
        env::var("OPENAI_API_KEY")?, 0.2,
    );
    let agent = Agent::builder(Arc::new(model))
        .name("assistant")
        .instructions("Answer clearly and briefly.")
        .build()
        .map_err(io::Error::other)?;
    let result = agent.run("Explain a Rust ownership rule in one sentence.").await
        .map_err(io::Error::other)?;
    println!("{}", result.content);
    Ok(())
}
```

### Python

```python
import asyncio
from ish import Agent, OpenAICompatibleModel

async def main():
    agent = Agent(
        name="assistant",
        model=OpenAICompatibleModel(model="gpt-4o-mini"),
        instructions="Answer clearly and briefly.",
    )
    try:
        result = await agent.run("Explain a Rust ownership rule in one sentence.")
        print(result.content)
    finally:
        agent.close()

asyncio.run(main())
```

### TypeScript

```typescript
import { Agent } from "ish-harness";

const agent = new Agent();
try {
  const result = await agent.run(
    "Explain a Rust ownership rule in one sentence.",
    {
      name: "assistant",
      model: { provider: "openai_chat", name: "gpt-4o-mini" },
      instructions: "Answer clearly and briefly.",
    },
  );
  console.log(result.content);
} finally {
  agent.close();
}
```

### Go

```go
import (
    "context"
    "fmt"
    "log"

    ish "github.com/ish-harness/ish-harness/sdks/go"
)

client, err := ish.NewClient()
if err != nil { log.Fatal(err) }
defer client.Close()
agent := ish.NewAgent(client)
result, err := agent.Run(context.Background(), ish.AgentRunRequest{
    Model: &ish.AgentModel{Provider: "openai_chat", Name: "gpt-4o-mini"},
    SystemPrompt: ish.StringPtr("Answer clearly and briefly."),
    UserPrompt: ish.StringPtr("Explain a Rust ownership rule in one sentence."),
})
if err != nil { log.Fatal(err) }
fmt.Println(result["content"])
```

### C#

```csharp
using System;
using Ish.Harness;

using var client = new IshClient();
var agent = new Agent(client, new AgentRunRequest
{
    Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
    SystemPrompt = "Answer clearly and briefly."
});
var result = agent.Run("Explain a Rust ownership rule in one sentence.");
Console.WriteLine(result.GetProperty("content").GetString());
```

### Java

```java
import io.github.ishharness.Agent;
import io.github.ishharness.IshClient;
import java.nio.file.Path;

try (var client = new IshClient(Path.of(System.getenv("ISH_NATIVE_LIBRARY")));
     var agent = new Agent(client, new IshClient.AgentRequest("Explain a Rust ownership rule in one sentence.")
         .model("gpt-4o-mini").systemPrompt("Answer clearly and briefly."))) {
  System.out.println(agent.run("Explain a Rust ownership rule in one sentence.").path("content").asText());
}
```

See the [SDK guide](sdks/README.md), the [Python](sdks/python/README.md), [TypeScript](sdks/typescript/README.md), [Go](sdks/go/README.md), [C#](sdks/csharp/README.md), [Java](sdks/java/README.md), and [C ABI](sdks/c/README.md) READMEs, and the [documentation site](https://ish-harness.github.io/).

## Core capabilities

- **Agents and tools:** shared run loop, model providers, host callbacks, cancellation, lifecycle hooks, subagents, typed output, evaluation, and streaming.
- **Virtual Data Plane and Blackboard:** persistent or in-memory context, documents, bounded retrieval, blob/object handles, scratchpads, and shared agent tools.
- **Sandboxed filesystem and permissions:** rooted filesystem tools, deterministic `eval_code` via `sandbox.eval_expression`, process/WASI execution, and Rust-owned permission checks.
- **Durable workflows and approvals:** replayable steps, SQLite-backed snapshots, approval/resume, execution claims, checkpoints, and reconciliation APIs.
- **Protocols:** MCP, ACP, A2A, and AG-UI protocol helpers and transport adapters.
- **Control Plane:** the optional `ish-server` HTTP/SSE daemon provides operational APIs, metrics, authentication, and SQLite inspection commands.

The [conformance guide](sdks/conformance/README.md) describes the checked contracts and limits. Benchmark methodology and reports are maintained in the [ISH benchmarks repository](https://github.com/ish-harness/ish-benchmarks).

## Rust headless task runner

The `ish` binary runs one task through the Rust agent API; it is separate from
`ish-server`, which serves the Control Plane and its SQLite inspection APIs.
Build it from this source checkout:

```bash
cargo run --release -p ish-harness --bin ish -- run \
  --model gpt-4o-mini --workspace . --mode readonly \
  --task "Summarize the project's main components"
```

Set `OPENAI_API_KEY` first. `OPENAI_BASE_URL` can point to an OpenAI-compatible
endpoint. The model can also be selected with `ISH_MODEL`, `OPENAI_MODEL`, or
`AZURE_AI_MODEL`; `--model` overrides those defaults. `--task-file PATH` reads a
task from a file, and `--task-file -` reads it from standard input. `readonly`
is the default and only mounts file-reading and expression-evaluation tools.
`--mode auto` also enables file changes and host-shell execution. The workspace
path roots the filesystem tools and sets the shell working directory; it does
not isolate shell access to host files. Shell children receive only a small
environment allowlist rather than inheriting application variables. This
reduces ambient credential exposure but is not a complete secret boundary:
the host shell can still inspect host files and other host resources. This is a focused
single-task runner, not an interactive coding application or a general-purpose
replacement for the SDK. It has no interactive approval mode; use `readonly` or
call the SDK directly when approval callbacks are required.

## `ish-server`

Run the optional server from a source checkout:

```bash
export ISH_ADMIN_API_KEY="replace-with-a-strong-secret"
cargo run -p ish-server --release -- serve --host 127.0.0.1 --port 8080 --db ./data/ish.sqlite3
```

The command serves the Control Plane API. `ish-server logs`, `inspect`, `workflows`, `inspect-workflow`, and `memories` provide SQLite inspection. An optional static asset directory can be served at `/` with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; the server works headlessly without it. See the [Control Plane guide](https://ish-harness.github.io/docs/integrations/control-plane).

## Building from source

From the repository root:

```bash
# Rust workspace and native C ABI library
cargo build --workspace --release --locked

# Go, C#, and Java load this library. Adjust the filename for your platform.
export ISH_NATIVE_LIBRARY="$PWD/target/release/libish_core.dylib"

# Python SDK: build/install the extension in its environment
uv sync --locked --directory sdks/python --extra all --extra dev

# TypeScript SDK
(cd sdks/typescript && npm ci && npm run build && npm run build:native)

# Go SDK checks
(cd sdks/go && go test ./...)

# C# SDK build
dotnet build sdks/csharp/Ish.csproj

# Java SDK tests
mvn -f sdks/java/pom.xml test

# Six-SDK differential conformance
python3 sdks/conformance/run.py --sdk all --require-complete --require-surface-complete
```

Use `libish_core.so` on Linux and `ish_core.dll` on Windows.

## Examples

Runnable examples for all six languages are maintained in the [ISH examples repository](https://github.com/ish-harness/ish-examples). See its README for the example index and setup instructions.

## ISH projects

- [ISH Code](https://github.com/ish-harness/ish-code) is the standalone Rust coding-agent CLI built on this runtime.
- [ISH documentation](https://ish-harness.github.io/) explains setup, agents, memory, context, workflows, and integrations.
- [ISH examples](https://github.com/ish-harness/ish-examples) contains runnable projects for all six SDKs.
- [ISH benchmarks](https://github.com/ish-harness/ish-benchmarks) contains benchmark methodology, suites, and saved results.

## License

Apache License 2.0. See [LICENSE](LICENSE).
