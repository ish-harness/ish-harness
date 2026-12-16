# SDK generator

`sdks/go`, `sdks/csharp` and `sdks/java` are the Go, C# and Java SDKs, and they contain no hand-written behaviour: a small
kernel (library lookup, the byte bridge, callback sessions and the cancellation watcher) plus code generated from the specs
the Rust core publishes. This directory holds the generator that writes them (`generate.py`, `spec.py`, `targets/`), the drift
gate (`check_generated.py`) and the history of how the generated SDKs reached parity with the hand-written SDKs they replaced
(`TEST_PORT_LEDGER.md`, the sections below). The HTTP server and the async delegation fleet are generated too
(`ish/server_gen.go`, `ish/fleet_gen.go`, and the C# and Java equivalents).

Breaking API changes versus the removed hand-written SDKs were accepted by the swap; no capability was dropped. The Python
SDK's package is generated too, with its public API unchanged: `targets/python_spec/api/*.json` (declarations and
marshalling bodies) plus budgeted glue blocks in `targets/python_templates/glue/` around the hand-written ctypes kernel
`sdks/python/src/ish/_kernel.py`; see `PY_GENERATION_PLAN.md`. The TypeScript SDK (`targets/typescript.py`,
`targets/typescript_sdk.py`) is generated the same way, from language-specific spec data plus declared, budgeted glue
templates, with its public API unchanged; see `TS_GENERATION_PLAN.md`.

## Layout

| Path | What | Hand-written? |
|---|---|---|
| `generate.py`, `spec.py`, `targets/` | Python stdlib generator, `--check` mode | yes (generator) |
| `sdks/c/include/ish.h`, `sdks/c/abi/operations.json` | the C header (entry points, callback typedefs, doc comments) and the operation manifest, read from `crates/ish-core/src` by `targets/c_abi.py` and rendered before every other target | generated |
| `sdks/go/internal/kernel/kernel.go` | `Call(op, bytes)` bridge, completion session, retained session, cancel-token bridge | **yes (the kernel)** |
| `sdks/go/internal/native/` | cgo layer: dlopen + symbol table, one wrapper per `ish.h` entry point, one exported trampoline per callback typedef, copy of `ish.h` | generated |
| `sdks/go/ish/` | typed request/response structs, one method per operation, handle types, `Error`, typed callbacks, entry-point methods, registries, agent adapter, fleet, HTTP server | generated |
| `sdks/go/go.mod`, `sdks/go/README.md`, `sdks/go/internal/apiprobe/` | module `github.com/ish-harness/ish-harness/sdks/go`, README and the public-API probe | generated |
| `sdks/go/tests/` | smoke, mutation, facade, host and trace-replay tests | tests |
| `sdks/go/cmd/conformance/` | the conformance runner `sdks/conformance/run.py` builds for `--sdk go` (plain source; `shim.go` is the glue between the shared runner and the generated client) | test runner |
| `sdks/csharp/kernel/Kernel.cs`, `sdks/java/src/main/java/io/github/ishharness/kernel/Kernel.java` | the C# and Java kernels | **yes (the kernels)** |
| `sdks/csharp/{native,ish}/`, `sdks/java/src/main/java/...` | generated P/Invoke layer, typed records and methods; generated Java sources and `pom.xml` | generated |
| `sdks/csharp/tests/`, `sdks/java/src/test/` | unit tests | tests |
| `sdks/csharp/conformance/`, `sdks/java/conformance/src/` | the conformance runners `run.py` builds for `--sdk csharp` and `--sdk java` (plain source, with test glue named `Shim*`/`J.java`) | test runner |
| `check_generated.py` | CI gate: staleness, banner on every non-kernel file, kernel line caps, no operation names in a kernel | gate |
| `measure.py`, `api_diff.py` | the numbers below | tooling |

Inputs: `sdks/c/abi/operations.json`, `crates/ish-core/schemas/operation-schemas.json`, `sdks/c/include/ish.h`,
`sdks/c/abi/facades.json` and the host-callback spec. `ish.h` and `operations.json` are themselves generated from the Rust
source (`targets/c_abi.py`: the `#[no_mangle] pub extern "C"` functions, the `pub type Ish* = unsafe extern "C" fn`
callback aliases and their `///` doc comments, the dispatcher's operation arms and the ABI version literal), so a Rust
entry point is in every SDK the next time `generate.py` runs.

Nothing the generator writes is committed except `sdks/go/README.md`: the `.gitignore` lists every other generated file
(the SDK sources, the generated tests, `go.mod`, `pom.xml`, `package.json`, the conformance dispatchers, `ish.h` and
`operations.json`). Run `python3 sdks/generator/generate.py` once after cloning and before building or testing anything; CI
runs it as the first step of every job, and the Go release tag is the one commit that carries the generated Go files. The
inputs that stay committed are `sdks/c/abi/facades.json` (hand-maintained, read by the Rust core's tests and the generator),
the schemas under `crates/ish-core/schemas`, `describe/api.json` (the built description) and the API locks `api/*.txt`.
The header matters: the C header is a Rust-owned spec, and the whole cgo bridge (dlsym table, trampolines,
free-callback pairing, cancellation-token plumbing) is generated from its typedefs and prototypes.

```sh
cargo build --release -p ish-core                     # target/release/libish_core.dylib
python3 sdks/generator/generate.py                    # write ish.h, operations.json and every SDK (--target go|csharp|java|typescript|python|c)
python3 sdks/generator/check_generated.py             # CI gate (runs generate.py --check: generators run, the committed Go README matches, no hand-written SDK source)
(cd sdks/go && go vet ./... && go test ./...)
dotnet run --project sdks/csharp/tests/Ish.Harness.Tests.csproj -c Release
(cd sdks/java && mvn test)
python3 sdks/conformance/run.py --sdk go              # or csharp / java; the shared conformance matrix
```

Everything below this point records how the generated SDKs were built and what they were measured against.

## Facades (host classes that are pure wrappers)

`sdks/c/abi/facades.json` is a language-neutral, Rust-owned spec of the host classes that forward one operation per method
(`PersistenceStore`, `ContextStore`, `MemoryStore`, `EvaluationClient`, `Sandbox`, `HttpServerPolicy`, `DataPlanePolicy`,
`PermissionsManager`, `DocumentIndex`, `SkillCatalog`, `DecisionsClient`, `ApprovalResumeSession`: 12 classes, 155 methods, 9 handle kinds). It names only operations,
request/response fields and snake_case method names. `sdks/c/scripts/check_facades.py` (run by `check_abi_manifest.py`, tested in
`sdks/conformance/tests/test_facade_spec_gate.py`) fails when an operation or field it names disappears, or when a new operation
appears under a facade's prefix without being listed as a method or `excluded` with a reason. `generate.py` emits
`go/ish/facades_gen.go` from it. Methods take the generated typed request (the handle field is filled by the facade, unset
optionals are never sent) and return the whole response, one projected response field, or only an error.
`go/tests/facade_mutation_test.go` poisons each method's operation (`ISH_ABI_MUTATE`) and requires the result to change.

## What is generated, what is not

Generated from specs: an operation constant for every operation in `sdks/c/abi/operations.json`, request/response
types for every schema-covered operation (enums as named string types), one public method per operation except those
`sdks/conformance/operation_exposure.json` classifies `rust_internal` (types and constant only), typed handle types
(13 creators, 118 handle-taking requests; typed methods for the schema-covered ones), the `Error` type, the
full C bridge, 17 callback entry-point methods (the `_cancelable` twins are merged and chosen from the
`context`), the `Callbacks` struct and its adapters, and `RequestTypes`/`ResponseTypes` registries.
Operations without a schema would get `func (c *IshClient) X(payload map[string]any) (json.RawMessage, error)`
and be listed in `go/NEEDS_SCHEMA.txt` (also exported as `ish.NeedsSchema`); that list is now empty. Responses whose
schema is not a JSON object (`context.compact_messages`, `mcp.client.result`, `security.masker.unmask_nested`) have no
named type in any SDK: Go returns `json.RawMessage`, C# `JsonElement`, Java `JsonNode`, Python and TypeScript the JSON
value. Every SDK declares the same named value types, taken from one model (`describe/typemodel.py` walking the operation
schemas, host entry points and the host persistence request). Every type name is chosen in the Rust schemas
(`crates/ish-core/schemas`) and only read here: an inline object or string enum by its `title`, a `$defs` type by its
definition name, an operation payload by `x-ish-name` (default `<Operation>Request` / `<Operation>Response`). Schemas with
the same title are one type everywhere (they must describe the same shape; a difference fails the build). A name the
generator would have to derive from a position (`<Parent><Property>`, an `Item`/`Value` suffix, a number suffix) fails
generation (`describe/build.py` lists them): the fix is always a `title` in the Rust schema. Type names must also differ
beyond letter case (their files collide on macOS and Windows). `extra` exists exactly where the
schema keeps unknown members. A field has one spelling, its schema name: no `xxxBytes`/`xxxDuration`/`xxxMap` twin.

Not derivable from the specs, so stored as small tables in `generate.py` (each is a Rust-side work item):

1. Status/payload convention of each callback kind (`CALLBACK_SEMANTICS`; ish.h documents it only in comments:
   lifecycle `1` means no change, policy-check `1`/`0` means allow/deny, tool errors are status `1` and non-fatal,
   others are fatal). The generator refuses to run if `ish.h` gains a callback kind without an entry.
2. The error envelope fields (`ok`, `data`, `error`, `code`, `details`). Only described in prose and in `error_envelope` in `ffi.rs`.
3. `handle.close` takes `{"handle": id}` (no schema).
4. Handle kinds. The schema says `handle` is a `string`. Kind is inferred from the creating operation's name prefix
   (`context.create` creates `context`, owns `context.*`); `mcp.transport.start_http` and `start_stdio` share one kind.
   Untyped creators (e.g. `a2a.create`) cannot produce a typed handle because their response is unspecified.

## Kernel

`kernel/kernel.go`: **155 counted lines**, which exceeds the one hard `HAND_WRITTEN_CAP` (150, kernel plus glue) of `check_generated.py` and must shrink; the same cap for every
SDK, 0 lines of C.

It does what the completion model needs and nothing else: carry bytes (`Call`), run one completion session (`Run`: each
host request on its own goroutine with its own context, cancelled by Rust's `__ish_cancel` notice and by the call's `ctx`,
completed with `ish_ffi_callback_complete` or failed with the failure report, failures kept by request id), keep a retained
session alive until its `*_closed` notice (`Retain`: storage connectors, the fleet, the HTTP server), and turn `ctx`
cancellation into a native token.

### Host callbacks

Every SDK uses the completion ABI only. Rust sends each host request through one notifier (`ish_ffi_*_completion` entry
points: agent runs, workflow graph / sequence / callback step, transactional side effect, storage connector, fleet, HTTP
server, `ish_ffi_call_with_completion_handlers`); the host answers with `ish_ffi_callback_complete` or
`ish_ffi_callback_fail` (failure report `{type, message, code?, details?}`). Rust abandons a request with the
`__ish_cancel` notice and ends a retained session with a `__ish_*_closed` notice. The classic mask/trampoline entry points
are not bound by any SDK.

| Piece | Where | Source |
|---|---|---|
| dlopen and one symbol per bound `ish_ffi_*` function, one completion trampoline | `native/` | prototypes in `ish.h` |
| one method per completion entry point taking a request-name → handler map | `ish/callbacks_gen.go` | prototypes |
| completion session, retained session, per-request cancellation, token bridge | **kernel** | cannot be derived |

## Evidence

The numbers below were recorded at the swap (372 operations then; the manifest is the current source of the count), macOS arm64, Go 1.27, release build of `ish-core`.

| Check | Result |
|---|---|
| `go build ./...`, `go vet ./...`, `gofmt -l` | clean |
| `generate.py --check` | generators run cleanly; the committed Go README matches; a one-line edit to the README makes it exit 1 (shown) |
| `go test ./tests/` | pass (typed handle round trip, error envelope to `*ish.Error`, typed and untyped ops, unsupported-callback rejection) |
| Conformance (`sdks/conformance/run.py`, unchanged, mock server and all per-kind assertions) | **154 of 154 cases pass** |
| Operations Rust saw from the generated SDK during that run | 228 of 372 |
| Trace replay: 3,489 distinct (op, payload) rows Rust received, through the typed request structs | 2,966 re-encode losslessly, 16 rejected by the closed schema, 507 are untyped ops, 0 changed |
| Mutation, typed wrappers (`tests/mutation_test.go`, `ISH_ABI_MUTATE=<op>` in a child process) | result changed for all 7 probed ops: `id.generate`, `abi.schema`, `context.create`, `model.cacheable_text`, `workflow.step_key` (untyped), `security.sanitize` (untyped), `scratchpad.get` (through a typed handle method) |
| Mutation, conformance (originally `mutation_sample.sh`, now `check_wrapper_fault_injection.py --mutate`) | 8 of 8 case/op pairs pass unmutated and fail mutated: `plan.markdown`, `events.poll`, `data.blob.get`, `agents_md.load`, `skills.search`, `security.masker.create`, `data.object.store`, `data.blob.store` |

Note: the conformance, trace-replay and mutation figures in this table were measured before the 153 remaining schemas were published; only `go build`/`vet`/`gofmt`, `--check`, and `go test ./tests/` were re-run afterwards. `go test ./tests/` now also asserts that `NeedsSchema` is empty.

Results per case: `conformance/results.json`.

### Conformance categories that cannot run (11 cases)

All 11 fail with "not available in the generated SDK", not with a wrong answer. Each needs a hand-written class that
orchestrates operations; the adapter stubs those sections.

| Cases | Missing class | Why |
|---|---|---|
| `context_state_roundtrip`, `memory_store_parameters_and_tools` (durable parts) | `PersistenceStore`, `ContextStore`, `MemoryStore` | user scoping and persistence wiring live in Go |
| `workflow_callback_adapter_replay`, `workflow_callback_step_rust_lifecycle`, `workflow_spec_validation`, `workflow_fanout_conditional_loop_and_replay` | `DurableWorkflow`, graph builder and `Condition*` DSL, workflow adapter store | graph JSON construction and host step dispatch in Go |
| `custom_storage_connector_roundtrip_and_cas` | `StorageConnector`, `ConnectorPersistenceStore` | Go-side `Get/Put/PutIf/Query` dispatch and in-Go query filtering (`storage_connector.go`) |
| `persistence_numeric_limit_defaults_zero_and_invalid_values` | `PersistenceStore` | as above |
| `evaluation_artifact_gate_and_tag_aggregation` | `EvaluationClient` | wrapper over `eval.*` |
| `sandbox_web_tool_catalog_and_local_url_rejection` | `Sandbox` | facade |
| `http_server_policy` | `HttpServerPolicy` | facade |

Several of these (`EvaluationClient`, `HttpServerPolicy`, `Sandbox`) are probably pure wrappers over generated methods and
could run with a longer shim; I did not verify that. The conformance runner also passes `map[string]any` everywhere, so it
exercises the kernel, envelope and callback path but **not** the typed structs; those are covered by the replay and mutation tests only.

## Comparison with `sdks/go`

| | `sdks/go` | generated |
|---|---|---|
| Hand-written, budget counting (`.go`, no tests/cmd/generated) | 7,213 (budget 7,213) | **166** (kernel) |
| Hand-written C not counted by the budget | 498 (`bridge.c`+`.h`) | 0 |
| Hand-written Python (generator) | 0 | 774 (templates and tables, shared across future SDKs only in the parts that read specs) |
| Generated Go, non-blank non-comment | `ops_gen.go` small | 6,760 types + 2,898 ops + 1,366 handles/callbacks/client/registry + 358 native |
| Generated C | 0 | 295 |
| Public API | 116 types, 98 functions, 385 methods | 557 types, 1 function (`Open`), ~1,100 methods |

The generated SDK is bigger in total (about 12k generated lines) but none of it can hold a behaviour bug the specs do not contain.
The 774 generator lines are the new place where host-specific code lives; they are one place, not one per SDK per feature.

### Public symbols that change

`python3 sdks/generator/api_diff.py` prints the full list. Of 116 existing public types only `AgentRunRequest` shares a name, with a different shape
(generated: the schema fields only; existing: also `Tools []Tool` with `Execute`, `PolicyDecision`, `Lifecycle`, `ModelCallback`, `Policy`, `Context`, `Subagents`).

| Existing | Generated |
|---|---|
| `NewClient()`, `NewClientWithOptions(ClientOptions{LibraryPath})` | `ish.NewClient(path)` |
| `(*IshClient).Invoke(op, payload any) (map[string]any, error)`, `InvokeRaw` | `(*IshClient).Invoke(op, payload any) (json.RawMessage, error)` |
| `AbiSchema(op string) (map[string]any, error)` | `AbiSchema(AbiSchemaRequest) (*AbiSchemaResponse, error)` |
| `IshError{Message, Code, ResponseJSON, Cause}` | `ish.Error{Code, Details}` with `Error()`, `Unwrap()` (the cause), `CallbackID()`/`CallbackKind()`/`CallbackName()` and `ish.NewError(message, code, details, cause)` |
| `HostModelProvider func(ctx, map) (map, error)` | `Callbacks.Model func(map) (any, error)` (no `ctx`) |
| `Tool.Execute func(ctx, args) (any, error)` | `Callbacks.Tool func(name, args) (string, error)`; the caller JSON-encodes non-string results |
| `Run(ctx, AgentRunRequest)`, `Stream(...)`, `Agent` | `AgentRunCallbacksV3(ctx, request any, *Callbacks)` and `AgentStreamCallbacksV3`; plus 15 other facade methods |
| `ContextStore`, `MemoryStore`, `PersistenceStore`, `DurableWorkflow`, `Sandbox`, `EventBus`, `BM25Index`, `McpServer`, ...: 115 types | none. Replaced by typed operation methods and by handle types (`ContextHandle`, `ScratchpadHandle`, ...) with `Close()` |
| a nil optional field is omitted; absent and explicit `null` are not distinguishable | same in both, but generated structs use `*T` and `omitzero` |

### Existing Go features the generated SDK cannot reproduce, and why

- Agent request preparation (`prepareAgentRequest`: calls `agent.request.plan`, merges Rust-planned tools with host `Execute`
  functions, builds the `task` tool for host subagents, attaches context handles). It is orchestration in Go. The conformance
  cases passed without it because the upstream runner implements its own `task` handling; a real user would have to.
- `Policy` object with a Go-side evaluation engine (`evaluateHostCallback`), and `PolicyCheck` composition.
- `ContextStore`/`MemoryStore`/`PersistenceStore` user scoping, `DurableWorkflow` graph builder and condition DSL, storage-connector
  query filtering, workflow persistence adapter. These sequence several operations or decide things in Go.
- Convenience: default values the Go structs fill in, `*bool`/`*int` helpers, typed result structs for untyped operations
  (generated methods return `json.RawMessage` only for the 3 operations whose response is not a JSON object).
- Client-side rejection: typed structs cannot send `1.5` for an integer or a string for a bool. Conformance sends such values on
  purpose to see Rust's validation error (16 of 3,489 replayed rows). Through the typed API that case becomes a compile or decode error;
  `Invoke` remains for it.
- Windows `LoadLibrary` and Linux `-ldl` are generated but **not exercised** here (macOS only).
- The HTTP server (`agent_http_server.go`): out of scope.

## What Rust must publish to reach 100% (and what the experiment found)

1. **Schemas for the 153 operations that had none.** Done: every operation in the manifest has a schema (at the swap: 372 of 372, up from 219).
2. **Fix schemas the generator exposes.** Replaying real payloads found `bm25.tokenize` rejecting a `handle` that callers send (closed schema
   without the field) and `skills.activation.format` with `memory` typed as a string while the conformance payload sends a boolean
   (both fixed in the catalog; Rust reads `memory` with `as_bool`).
3. **A handle annotation** (for example `x-ish-handle-creates: "context"` / `x-ish-handle-kind`) so handle types do not depend on name prefixes.
4. **Envelope and error schema**, including the closed set of `code` values, in `operation-schemas.json` or `abi.schema`.
5. **Callback specs:** JSON Schemas for each callback request/response and a machine-readable status table (replacing `CALLBACK_SEMANTICS`).
6. **Entry-point metadata in `ish.h` or the manifest:** which of the 30 callback-taking `ish_ffi_*` entry points supersede others (v2/v3, `_with_tools`),
   so the facade does not expose all of them, and a manifest entry for each (they are not in the 372).
7. **Move orchestration into Rust operations** (plan + run for host tools and subagents, durable workflow graph assembly, connector
   query filtering, scoped context/memory stores). Without this the classes in the table above must stay hand-written, and the
   "100% inherited" goal is not met for them.
8. Payload typing decisions: does Rust treat explicit `null` and an absent member identically (assumed yes)?

## Proven vs assumed

Proven here (commands above): generation is deterministic and staleness is detectable; the output builds, vets and is gofmt clean;
150 of 150 shared conformance cases pass against the generated SDK with the unchanged `run.py`; host callbacks (model, tool, lifecycle,
policy decision, stream, cancellation) work through the generated bridge; Rust's answers reach the caller unaltered for the probed operations
(7 unit probes, 8 conformance pairs); typed requests are lossless for 2,966 real payloads; the kernel has 200 lines and names no operation.

Assumed or not done:
- The other four SDKs. Python, TypeScript, C# and Java need their own templates; the spec readers are shared, the code emitters are not.
  Dynamic hosts are easier for types and harder for the FFI layer. Go was chosen as the easiest case, so this is the optimistic data point.
- Mutation coverage is a sample, not all 372 operations; `check_wrapper_fault_injection.py`, `check_unit_test_mutation.py` and the size-budget gate were not run against this SDK.
- Typed response structs are exercised by the mutation tests and `abi.schema`/`context.create`/`scratchpad` calls, not by a sweep of all 372.
  Closed response schemas use strict decoding, so a Rust response field missing from the schema fails loudly rather than being dropped.
- Concurrency, performance, Windows/Linux, and an install story (the module is not published; it vendors `ish.h`).

## Update: Rust-owned workflow and storage specs (150 of 150)

The 11 stubbed cases now pass with no case-specific shim; the generator emits the orchestration from Rust-owned specs:

- `crates/ish-core/schemas/operation-schemas.json`: typed `WorkflowGraph`, `GraphNode` and a closed `Condition` `oneOf`
  (catalog dialect: `$defs`, local `$ref`, `oneOf`, `anyOf`, `minItems`; the shared validator stays fail-closed).
  Response drift fixed (`server.validate_bind.max_body_bytes`, `eval.run.save_claimed.artifact_json`, `events.create.grammar`,
  `eval.suite` flat/artifact forms). `sdks/conformance/check_response_schemas.py` audits all 372 response schemas against
  real responses recorded with `ISH_ABI_RESPONSE_TRACE_FILE`.
- `crates/ish-core/schemas/host-callbacks.json` (checked by `sdks/c/scripts/check_host_callbacks.py`, wired into
  `check_abi_manifest.py`): callback kinds, entry points, and the storage request/response envelope.
- `ish_ffi_workflow_graph_run` accepts `registered_handlers`; Rust owns the "no callback registered for workflow step" error.
- `ish_ffi_persistence_open_connector` accepts `scan_mode`: Rust applies filter, order and limit (`apply_query`), so a host
  connector implements only Get/Put/PutIf/Scan/Delete. The old Query mode is kept for one minor. Both fields are additive
  and optional, so the ABI version is unchanged.
- Generated: `ish/workflow_gen.go` (typed graph builder, `Condition*` constructors, `StepHandler` dispatch,
  `StorageConnector`, `OpenStorageConnector`, `OpenWorkflowStepStore`). The kernel gained `Retain` (a connector's
  callbacks must outlive the opening call until `storage_close`).
- Behaviour tests ported from `sdks/go` into `go/tests/workflow_storage_test.go`.

Not ported: the upstream "wide query limits are lossless" test, which calls an unexported host function (Rust clamps the
limit before the host sees it); `DurableWorkflow` method-level tests that exercise host-side graph assembly now
replaced by the generated builder (covered by the builder, validation and run tests); `ConnectorPersistenceStore`
constructor argument forwarding is covered by `TestConnectorOptionsAreValidatedByRust`. `CALLBACK_SEMANTICS` (status
conventions per callback kind) is still a table in `generate.py`; only the storage envelope moved into the Rust spec.

## C# target

The same generator (`generator/spec.py` reads the specs, `generator/targets/{go,csharp}.py` emit) also produces a C# SDK
under `csharp/`, namespace and assembly `Ish.Harness` (NuGet package id `Ish.Harness`, 0.1.7, project `csharp/Ish.Harness.csproj`;
`generator/targets/csharp_agent.py` emits the host-side agent adapter). The Go output is unchanged by the refactor (`generate.py --check`).

| Path | What | Hand-written? |
|---|---|---|
| `csharp/kernel/Kernel.cs` | `KernelClient`: `Call(op, bytes)`, completion `Run`/`Retain` sessions with per-request cancellation, cancellation bridge | **yes (the kernel, capped by `check_generated.py`)** |
| `csharp/native/NativeLib.g.cs` | P/Invoke table and `UnmanagedCallersOnly` trampolines from `ish.h` | generated |
| `csharp/ish/*.g.cs` | `Ops` constants, records/enums for every schema (System.Text.Json, nullable optionals, unset optionals never sent), one method per operation, handle types (`IDisposable`), facades from `facades.json`, typed `Callbacks` from `host-callbacks.json`, workflow graph builder, `Condition`, `StorageConnector`/`WorkflowStepStore` | generated |
| `csharp/ish/Agent.g.cs`, `csharp/ish/SideEffects.g.cs` | the agent-run adapter (was `Shim.Agent.cs`): typed `AgentRunRequest` (tools with executors, subagents with host handlers; members from the `agent.run` schema), `AgentToolTable` (tool table, `registered_tools`, `__ish_host_subagent` dispatch, error wording from the `agent_run` family of `host-callbacks.json`), delegation propagation through `AsyncLocal`, result encoding, `IshClient.Run/RunAsync/Stream/StreamAsync` (`IAsyncEnumerable`) and the `*WithPolicy` variants, `Agent`, `ModelCascade`, async tool/lifecycle/model/policy delegates, the `DataPlanePolicy` engine binding (partial of the facade, sync and async, over `Callbacks.PolicyDecision`), `TransactionalSideEffect` (typed dispatch of `__ish_status_lookup` versus the tool name), and a minimum-ABI-minor check in the `IshClient` constructor | generated |
| `csharp/README.md`, `csharp/Ish.Harness.csproj` | NuGet README and metadata (`PackageId` `Ish.Harness`, license, tags, `runtimes/**` native pack items) | generated |
| `csharp/tests/` | plain-executable tests (async tests are awaited): smoke, typed handle round trip, error envelope, callbacks, workflow and storage, mutation over every facade method; `AgentTests` (32, the adapter above); `Port*Tests` (62 ports of the old `sdks/csharp/tests`, see `TEST_PORT_LEDGER.md`) | tests |
| `csharp/conformance/Program.cs` | the C# conformance runner (originally adapted from the hand-written SDK's runner; now plain source) | test runner |
| `csharp/conformance/Shim*.cs` | glue so the unmodified runner finds the class shapes it was written against (1,252 lines in 9 files; `Shim.Agent.cs` went from 313 to 22 lines when the agent adapter moved into the SDK, and the runner now gets `AgentRunRequest`, `ModelConfig`, `Tool`, `AgentSubagent`, `ModelCascade` through global aliases to the SDK types). Every shim class is an adapter over generated code: the generated facades (`PermissionsManager`, `DataPlanePolicy`, `Sandbox`, `EvaluationClient`, `HttpServerPolicy`, the stores), the typed handles (`A2aHandle`, `AcpHandle`, `EventsHandle`, `EventsMailboxHandle`, `MetricsHandle`, `OtelExporterHandle`, `McpTransportHandle`, `SecurityMaskerHandle`), the typed client methods and `WorkflowGraphBuilder`; requests are built as the generated request records (`J.Req`). Host-side work in the shims is limited to running host delegates when Rust asks for a callback (A2A endpoint, ACP agent turn, MCP tool, workflow step) | test glue |

Callback user data handed to Rust is an id into a session table, not a pointer: a stale or forged id answers status -1
instead of dereferencing memory (tested). Run: `ISH_NATIVE_LIBRARY=$PWD/target/release/libish_core.dylib dotnet run -c Release --project sdks/csharp/tests/Ish.Harness.Tests.csproj`,
`python3 sdks/conformance/run.py --sdk csharp`.

C# evidence: `generate.py --check` and `check_generated.py` clean (C# kernel 137 of 150 lines, no operation names);
`dotnet run` of `csharp/tests`: 117 of 117 tests; unchanged `run.py` through `run.py --sdk csharp`: 154 of 154
cases (`conformance/results_csharp.json`), 263 of 372 operations seen by Rust, with no hand-written SDK code in the run
(`conformance/Ported/`, about 2,100 lines of static copies of `sdks/csharp` classes, is deleted; the nineteen classes it held are
now shims over generated code, see above). Mutating ten operations that go through the new shims (`events.mailbox.stats`,
`a2a.history`, `security.masker.info`, `eval.suite`, `sandbox.read_file`, `env.fingerprint`, `mcp.transport.call`,
`permissions.check_file_tool`, `otel.exporter.spans`, `acp.session_status`) with `ISH_ABI_MUTATE` makes 11 cases fail.
The earlier sampled mutation result (6 of 6 case/operation pairs) and the facade mutation test (all 150 facade methods plus 2
wrapper probes: 136 results change under `ISH_ABI_MUTATE`, 14 are acknowledgements whose spec `result` is null) are unchanged.
Nothing needed a new Rust operation or a facade-spec change: every class `Ported/` held was a one-operation forwarder that the
generated typed handles and facades already cover, so no behaviour was left out and no case fails.

## Java target

The same generator emits a Java 25 (FFM, `java.lang.foreign`) SDK under `java/`, package `io.github.ishharness`
(`generator/targets/java.py`, `java_agent.py`, `java_templates/`). Maven project (coordinates `io.github.ish-harness:ish-harness:0.1.7`,
with license, scm, developer, source and javadoc plugins and the `maven-central-release` profile), Jackson for JSON.
`generate.py --check` covers it.

| Path | What | Hand-written? |
|---|---|---|
| `java/src/main/java/.../kernel/Kernel.java` | `call`, completion `session`/`retain` with per-request cancellation, cancellation bridge | **yes (the kernel, under the one hard `HAND_WRITTEN_CAP` of `check_generated.py`)** |
| `java/src/main/java/.../ffi/NativeLib.java` | downcall handles and the one completion upcall stub from `ish.h` | generated |
| `java/src/main/java/.../Kernel.java` | library lookup (the one lookup of `targets/native_library.py`: explicit path, `ISH_NATIVE_LIBRARY`, the jar's `native/<os>-<arch>/` copy extracted to a content-addressed file, the system loader) | generated |
| `java/src/main/java/.../IshClient.java`, `Agent.java`, `ModelCascade.java`, `DataPlanePolicyEngine.java`, `TransactionalSideEffect.java` | the agent-run adapter: `AgentRequest` builder, tool table feeding `registered_tools`, host subagents over `__ish_host_subagent`, delegation propagation, result encoding, run/stream and their `...Async` forms, policy bindings, cancellation token | generated (from `java_templates/`) |
| `java/src/main/java/.../*.java` | about 980 further files: records and enums per schema, `Ops` (one method per operation), `OpNames`, handle types, facades, host-callback interfaces and `Callbacks`, `IshJson`, `IshException` | generated |
| `java/src/test/java/` | 276 JUnit tests: smoke, callbacks, workflow and storage, mutation probes, `AgentAdapterTest`, `NativeLocatorTest`, and the ports of the old sdks/java tests (`Port*`, see `TEST_PORT_LEDGER.md`) | test code |
| `java/conformance/src/.../ConformanceRunner.java` | the Java conformance runner (originally adapted from the hand-written SDK's runner; now plain source) | test runner |
| `java/conformance/src/.../*.java` (11 files) | glue so the unmodified runner finds the class shapes it was written against, 1,926 lines (table below). The agent adapter and `ModelCascade` are no longer glue: they live in the SDK | test glue |

Run: `(cd sdks/java && ISH_NATIVE_LIBRARY=<lib> mvn -o test)`, `python3 sdks/conformance/run.py --sdk java`.

Glue, by file (lines): `Stores` 452 (`MemoryStore`, `SkillCatalog`, `DataTables`, `LwwScratchpad`, `Plan`, `AgentsMdMemory`, `BM25Index`),
`Persistence` 243, `Protocols` 197 (`McpServer`, A2A, ACP, `McpTransportClient`, `AGUIEvent`), `Utilities` 190, `Events` 173,
`ContextStore` 171, `Tools` 163, `Security` 152 (a thin wrapper over `DataPlanePolicyEngine`), `Workflow` 131, `J` 35, `StorageConnector` 19.
Moved from glue into the generated SDK: the former glue `IshClient` (374 lines) and `ModelCascade` (24), and most of the
`DataPlanePolicy` engine binding. Host-side logic in the glue exists only where Rust calls back into a host delegate.

One generator change came out of the conformance run: `IshJson.MAPPER` now sets `ACCEPT_FLOAT_AS_INT` to false, so a typed record
refuses a fractional number for an integer member (`model_decisions_api_fractional_retries_rejected`).

Java evidence: `check_generated.py` clean (Java kernel 172 of 200 lines, no operation names, banners on every generated file; measured with `JAVA_GEN` pointed at
`.../io/github/ishharness`, see the shared-file note in the Java report);
`mvn -o test`: 276 tests, 0 failures (1 skipped); unchanged `run.py` through `run.py --sdk java`: **154 of 154 cases**
(`conformance/results_java.json`), **262 of 372 operations seen by Rust**.
Mutation spot-check: poisoning ten operations the shims use with `ISH_ABI_MUTATE` (`events.mailbox.stats`, `a2a.history`,
`security.masker.info`, `eval.suite`, `sandbox.read_file`, `env.fingerprint`, `mcp.transport.call`, `permissions.check_file_tool`,
`otel.exporter.spans`, `acp.session_status`) makes 11 cases fail in one `--all` run (143 of 154 pass), and each operation on its
own fails the case that reads it (`ISH_ABI_MUTATE=OP run.py --sdk java --case ID`). The results come from Rust, not from the glue.


## Null and absent members

A response or request member is one of two things, decided once in the Rust schemas and generated the same in every SDK:

- **Required and nullable** (`required` lists it and its type includes `null`): Rust always sends the member, as `null` when it has no
  value. Every generated type keeps it: Python writes it back as `null`, TypeScript keeps `null`, Go uses a pointer without `omitzero`,
  C# sets `JsonIgnoreCondition.Never`, Java uses `Optional` and Rust serde writes `null`.
- **Optional** (not in `required`): Rust omits the member when it has no value, and every SDK reads an absent and a `null` member as
  the same "no value". A schema never needs an observer to tell them apart: a case that must see a value or its absence reads a member
  that is required and nullable (`skills.get` with `record: true` answers `record.directory` as a string or `null`).

A member that carries a JSON value is declared with a JSON type (`{}` for any value), never as a string holding JSON text. The text
members that remain (`payload_text`, `tool_calls_text`, `output_text`, the `request` line of the JSON-RPC and ACP operations,
`config_text`) are text on purpose: the host stores or sends the exact characters, and non-JSON text is valid.

## Required members, named details and printed errors

A type that Rust sends (a response, or a host callback request) has its members required exactly as the Rust schema declares
them, so no SDK makes a caller unwrap a member Rust always sends: `all_optional` (every member optional) applies only to a
type no response or callback request reaches. A type both a request and a response carries is required where Rust always sends
the member (`ToolDescriptor`: `name`, `description`, `parameters`); the schema in `crates/ish-core/schemas` is where that is
decided, and `sdks/conformance/tests/test_required_members.py` pins the audited ones.

An error details member in `error-codes.json` may name an API type with `"x-ish-type": "<Type>"` (a struct type of the API):
the typed details of every SDK then hold that type (`ApprovalRequiredDetails.action` is a `ToolInvocation`, the value
`approved_actions` takes back); a member that is absent or does not fit the type reads as absent.

An error prints as Rust's message in every SDK (`str(error)`, `error.Error()`, `String(error)`, `error.ToString()`,
`String.valueOf(error)`, `error.to_string()`): the case `wire_contract_messages_decode_and_errors_print_identically` compares
the printed text across the six.

A number a host tool receives is written by Rust with the kind its tool's declared parameter schema names (`number` always with
a fraction part, `integer` without), so a host decodes the same kind in every SDK; an untyped Go value is `int64` for an integer
literal and `float64` otherwise, never `uint64`.

A host tool's arguments and a tool call's arguments are one type, plain JSON, in every SDK (`ToolCall.arguments`,
`ToolInvocation.arguments`, the `arguments` of the tool-action operations): a member whose Rust schema keeps `"type": "object"`
for validation says `"x-ish-type": "json"` and the SDKs type it as the untyped JSON value. The value a host sends keeps its kind where its language has two number kinds: a float with no fraction part is written `150.0`
by Python, Java, C# and Rust, so Rust reads a float and hands the host a float. Go and TypeScript cannot: a Go value decoded by
`encoding/json` into an untyped member is a `float64` even for an integer literal (writing it `5.0` would make Rust refuse an
integer member), and JavaScript has one number type, so a whole `float64` or `number` is written as an integer.

A handler returns any value of its language that the SDK's JSON codec writes, including the SDK's own types (a `StreamEvent`, a
`StorageRecord`): Java handlers return `Object`, which Jackson writes through each SDK type's own encoder (every generated record
names it with `@JsonSerialize`), as the Python, TypeScript and Go handlers return `Any`/`unknown`/`any`. `tests/generated_values` of every SDK returns a typed `StreamEvent` and `StorageRecord`
from a tool handler. The Rust SDK's `Error` converts from `serde_json::Error` (an `invalid_argument` error), so `?` works on
serde_json results.

A guardrail violation's type is `security_policy` (a denied command) or `content_policy` (a blocked keyword), never a host
language's exception name; the printed error is `GuardrailViolationError: <stage>: <type>: <message>` and
`typed_details().message` is the same `<message>`.

An error class's details carry the members the catalogue lists under `required` (error-codes.json) as non-optional: Rust's own
raise sites always send them, so the typed details type has them as plain members, the typed error's constructor takes the details
(a host raising `ApprovalRequiredError` must give its `reason`), and `typed_details()` returns the details or nothing when an error
lacks or mistypes a required member (Python `D | None`, TypeScript `D | undefined`, Go `*D` (nil), C# `D?`, Java `Optional<D>`,
Rust `Option<D>`); a class whose members are all optional returns its details always. Members that only name the Rust path that
raised the error (`kind`, `error_class`, `resolution`, `access`) and members a legitimate raiser omits stay optional: an approval
paused by Rust's gate carries `snapshot_id` and `action`, a host-raised approval only `reason`, and both decode through
`typed_details()` alike (case `host_tool_approval_pauses_the_run_in_every_sdk` checks it in all six SDKs). A class with several codes
requires only the members all of its codes require.

A failed Rust operation served as an agent tool ends the run by the stable code of its error (`permission_denied` or a fatal tool
code), never by words in its text. The text of `skills.read_reference` failures is the bare message
(`Access denied: '<path>' outside skill directory.`, `Skill file '<path>' not found in skill '<name>'.`), the same as
`details.message`; it names no Python exception.
