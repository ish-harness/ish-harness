# `ish-harness` (Go SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Go](https://img.shields.io/badge/Go-1.26%2B-00ADD8.svg)](https://go.dev/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Official Go bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime. Build autonomous agents, tools, durable workflows, context stores, and MCP/sandbox integrations backed by the shared Rust core.

---

## Documentation

- **[Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[Go SDK Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Native library loading and runtime options.
- **[Agent API](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, lifecycle hooks, and execution.
- **[Model Providers](https://ish-harness.github.io/docs/integrations/models)** — Provider configuration and `ModelCascade` fallback.
- **[Persistence](https://ish-harness.github.io/docs/persistence)** — SQLite WAL, state snapshots, and approval gates.
- **[Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/go)** — End-to-end Go examples.

---

## Installation

```bash
go get github.com/ish-harness/ish-harness/sdks/go
```

Requires **Go 1.26+** with `cgo` enabled and the `ish_core` shared library (`libish_core.so` on Linux, `libish_core.dylib` on macOS, or `ish_core.dll` on Windows).

`NewClient()` locates the native library via `ClientOptions{LibraryPath: ...}` (`NewClientWithOptions`), `ISH_CONFORMANCE_NATIVE_LIBRARY`, `ISH_NATIVE_LIBRARY`, `ISH_CORE_LIBRARY`, parent `target/{release,debug}/` directories, or the system library search path.

---

## Quickstart

Set `OPENAI_API_KEY` (and optionally `OPENAI_BASE_URL`), then run an agent:

```go
package main

import (
	"context"
	"fmt"
	"log"

	ish "github.com/ish-harness/ish-harness/sdks/go"
)

func main() {
	client, err := ish.NewClient()
	if err != nil {
		log.Fatal(err)
	}
	defer client.Close()

	agent := ish.NewAgent(client)
	result, err := agent.Run(context.Background(), ish.AgentRunRequest{
		Model:        &ish.AgentModel{Provider: "openai_chat", Name: "gpt-4o-mini"},
		SystemPrompt: ish.StringPtr("Answer clearly and briefly."),
		UserPrompt:   ish.StringPtr("Explain a Rust ownership rule in one sentence."),
	})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println(result["content"])
}
```

---

## Key Capabilities

- **Agents & Go Tools** — Synchronous and streaming `Agent` execution with Go tool callbacks, `context.Context` cancellation, and policy hooks.
- **Model Providers & Cascades** — OpenAI-compatible, Anthropic, Gemini, and ordered `ModelCascade` fallback configuration.
- **Context, Skills & Memory** — `ContextStore` (progressive retrieval and optimistic concurrency), `SkillCatalog`, `MemoryStore`, and `ContextOffloader`.
- **Durable Workflows & Persistence** — SQLite WAL traces, state snapshots, approval gates, and resumable workflows.
- **MCP, HTTP & Sandboxing** — MCP client/transport helpers, `AgentHttpServer`, and sandboxed execution tools.

---

## Building from Source

From a clone of [`ish-harness/ish-harness`](https://github.com/ish-harness/ish-harness):

```bash
cargo build -p ish-core --release --locked
cd sdks/go
ISH_NATIVE_LIBRARY=../../target/release/libish_core.dylib go test ./...
```

(Use `libish_core.so` on Linux or `ish_core.dll` on Windows.)

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).
