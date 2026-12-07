# `ish-harness` (Go SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Go](https://img.shields.io/badge/Go-1.26%2B-00ADD8.svg)](https://go.dev/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Official Go bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime. Build autonomous agents, Go tool callbacks, durable workflows, context stores, and MCP/sandbox integrations backed by the shared Rust core.

---

## Official Documentation

- **[Getting Started & Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[SDK Installation Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Native library loading and platform targets.
- **[Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, streaming, cancellation, and subagents.
- **[Model Providers & Cascades](https://ish-harness.github.io/docs/integrations/models)** — OpenAI-compatible, Anthropic, Gemini, and `ModelCascade` fallback.
- **[Context & State](https://ish-harness.github.io/docs/api-reference/context)** — `ContextStore`, progressive retrieval, and optimistic concurrency.
- **[Persistence & Approvals](https://ish-harness.github.io/docs/persistence)** — SQLite WAL traces, state snapshots, and approval gates.
- **[MCP & Protocols](https://ish-harness.github.io/docs/integrations/protocols/mcp)** — MCP, A2A, ACP, and AG-UI integrations.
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

## Tools & Streaming

Register Go tool callbacks and stream events with `client.Stream` (see the [Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)):

```go
result, err := client.Stream(ctx, ish.AgentRunRequest{
	Model:      &ish.AgentModel{Provider: "openai_chat", Name: "gpt-4o-mini"},
	UserPrompt: ish.StringPtr("What is the weather in Boston?"),
	Tools: []ish.AgentTool{{
		Name:        "get_weather",
		Description: "Get the current weather for a city.",
		Parameters: map[string]any{
			"type":       "object",
			"properties": map[string]any{"city": map[string]any{"type": "string"}},
			"required":   []string{"city"},
		},
		Execute: func(_ context.Context, args map[string]any) (any, error) {
			return map[string]any{"city": args["city"], "forecast": "Sunny, 20C"}, nil
		},
	}},
}, func(event map[string]any) {
	fmt.Println(event["type"], event)
})
```

---

## Context, Workflows, Persistence & Protocols

Visit [ish-harness.github.io](https://ish-harness.github.io/) for complete guides on all runtime capabilities:

- **Context, Skills & Memory** ([Context docs](https://ish-harness.github.io/docs/api-reference/context)): `ContextStore` (progressive retrieval and optimistic concurrency), `SkillCatalog`, `MemoryStore`, and `ContextOffloader`.
- **Model Cascades & Interceptors** ([Models](https://ish-harness.github.io/docs/integrations/models) · [Interceptors](https://ish-harness.github.io/docs/api-reference/interceptors)): `ModelCascade` fallback, lifecycle hooks, guardrails, and policy callbacks.
- **Durable Workflows & SQLite WAL** ([Persistence](https://ish-harness.github.io/docs/persistence)): `DurableWorkflow`, traces, state snapshots, and approval gates.
- **MCP, HTTP & Sandboxing** ([MCP docs](https://ish-harness.github.io/docs/integrations/protocols/mcp)): MCP clients, `AgentHttpServer`, and sandboxed execution tools.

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
