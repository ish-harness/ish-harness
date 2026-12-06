# Go SDK for `ish`

This directory contains the Go bindings for the `ish-core` Rust runtime over the
versioned C ABI. It loads the shared library dynamically at runtime with `cgo`
(`dlopen` on Linux/macOS and `LoadLibrary` on Windows) and exposes idiomatic Go
clients, stores, workflows, sandbox controls, and protocol helpers backed by Rust.

## Runtime Prerequisites

- Go 1.26 or newer with `cgo` enabled
- Compiled `ish_core` shared library:
  - macOS: `libish_core.dylib`
  - Linux: `libish_core.so`
  - Windows: `ish_core.dll`

The shared Rust runtime is built and exercised in CI for Linux x86-64, Linux
ARM64 (AArch64), macOS ARM64, and Windows x86-64. Go compiles the wrapper for
the host target; the dynamically loaded Rust library must match that target.

`NewClient()` searches explicit options (`ClientOptions{LibraryPath: ...}` via
`NewClientWithOptions`), then checks `ISH_CONFORMANCE_NATIVE_LIBRARY`,
`ISH_NATIVE_LIBRARY`, and `ISH_CORE_LIBRARY`, and finally walks up to 6 parent
directories for `target/release/<lib>` or `target/debug/<lib>` before falling
back to the system shared library search path.

Build the shared library from the repository root with:

```sh
cargo build -p ish-core --release
```

## Quick Start

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go"
)

func main() {
	client, err := ish.NewClient()
	if err != nil {
		panic(err)
	}
	defer client.Close()

	store, err := ish.NewContextStore(client, "")
	if err != nil {
		panic(err)
	}
	defer store.Close()

	rev, err := store.Set("goal", "Verify Go SDK parity")
	if err != nil {
		panic(err)
	}
	fmt.Printf("Stored goal at revision %d\n", rev)

	_, err = client.Run(ctx, ish.AgentRunRequest{
		Model:        &ish.AgentModel{Provider: "openai_chat", Name: "gpt-4o-mini"},
		Context:      store,
		MaxTurns:     ish.IntPtr(8),
		SystemPrompt: ish.StringPtr("Use the blackboard context store when needed."),
		UserPrompt:   ish.StringPtr("Summarize goal"),
	})
}
```

## Included Surfaces

All core abstractions delegate to `ish-core` via the C ABI and share the same
Rust semantics as Rust, Python, TypeScript, C#, and Java:

- **Client & Agent Loop**: `NewClient`, `NewClientWithOptions`, `NewAgent`, `NewModelCascade`, `Run`, `RunAgent`, `Stream`, `StreamAgent`, `Invoke`, `AbiSchema`, `AbiValidate`, and `NewCancellationToken`.
- **Context, Search & Memory**: `ContextStore`, `BM25Index`, `LwwScratchpad`, `MemoryStore`, `AgentsMdMemory`, `SkillCatalog`, `ObjectTable`, and `BlobTable`.
- **Persistence & Workflows**: `PersistenceStore`, `RunnerCheckpointStore`, `DurableWorkflow` (`RunStep`, `Approve`, `Reject`, `ExecutionClaims`, `ReconcileClaim`), `TransactionalSideEffectSupport`.

### Dialogue, context, memory

Conversation history is stored when agent runs use a persistence handle and a
stable session ID. `ContextStore` holds working state; `MemoryStore` holds
searchable information shared across sessions. Both use in-memory state by
default. For durable state, pass the same `PersistenceStore` and non-empty
namespace to `NewContextStoreWithPersistence(client, storageDir, persistence,
namespace)` or `NewMemoryStoreWithPersistence(client, defaultScope,
persistence, namespace)`. Create a new store with that same namespace to load
its saved state. Use different namespaces for different tenants or users.
- **Security & Sandbox**: `PermissionsManager`, `DataPlanePolicy`, `SecretMasker`, `SecurityClient`, `GuardrailChecker`, `CycleDetector`, `Sandbox` (file operations, process sandbox, kernel isolation), `WebAgentTools`, and `FetchWebPage`.

`Sandbox.ExecuteKernelProcess` requires an explicit network boolean; pass
`false` unless outbound access is needed. Shell commands do not directly inherit
arbitrary application variables; they receive a reduced environment. This
reduces ambient credential exposure, but the shell can still inspect host files
and other resources, so it is not a complete secret boundary.
- **Orchestration, Protocols & Observability**: `SubagentSupport`, `AsyncJobStore`, `McpProtocol`, `McpServer`, `StartMcpStdioTransport`, `StartMcpHTTPTransport`, `ValidateAGUIEvent`, `FormatAGUISSE`, `HttpServerPolicy`, `AgentHttpServer`, `A2ARouter`, `ACPServer`, `ProgressiveContext`, `ApprovalResumeSupport`, `EvaluationClient`, `EventBus`, `BoundedMailbox`, `DurableMailbox`, `Metrics`, `MetricsInterceptor`, and `OTelInterceptor`.

`EventBus` exposes Rust-backed publish, subscribe, poll, history, inbox, and
diagnostic operations. It does not register Go callback handlers or dispatch
callbacks after publish.

See [`../c/README.md`](../c/README.md) for the underlying C ABI contract and
operation inventory.

## Build guide

```sh
cargo build -p ish-core --release
go -C sdks/go vet ./...
go -C sdks/go test -v ./...
```

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.


## Unified durable workflows

`DurableWorkflow` is the single workflow primitive (Python also exports it as `Workflow`). It supports operation-backed and host-callback steps, plus declarative fan-out/join, bounded `map` concurrency, JSON `Condition` routing and loops, approval gates, compensations, and replay. Conditions, reducers, scheduling, limits, and WAL replay are evaluated by Rust; callbacks supply named step work only. Pass an existing persistence handle to reuse caller-owned storage; closing the workflow does not close a caller-owned store.

Connector-backed setup: Go: `store, _ := NewConnectorPersistenceStore(client, connector, "Memory", 1024, "Reject")` and `NewDurableWorkflowWithStore(client, "review-42", store)`.

The legacy `StorageConnector.Query` uses Go `int`. Connectors that need the
full Rust `usize` range can also implement `WideStorageConnector.QueryWide`;
larger limits return an explicit range error when only the legacy method is
available.
