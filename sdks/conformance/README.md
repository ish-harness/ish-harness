# Cross-SDK differential conformance

This harness runs identical portable agent contracts against all six SDKs:
Rust (`sdks/conformance/rust`), Python, TypeScript, C#, Java, and Go (`sdks/go/cmd/conformance`).
Each test case gets a fresh local OpenAI-compatible mock server, and all six runners exercise
the same Rust core engine (`ish-core` shared library and C ABI). The runner
captures the actual model request and checks each binding's visible result,
lifecycle effects, and tool effects.

The machine-readable contract and scope classification are in
[`capabilities.json`](capabilities.json); deterministic inputs and expected
outputs are in [`cases.json`](cases.json). The runner fails if an SDK cannot be
run, if an expectation fails, or if SDK observations differ. Missing runtimes
are not treated as skips.

## Native platform coverage

The CI workflow is configured to run the same six-SDK tests and mock-model
conformance suite on four native targets: Linux x86-64, Linux ARM64 (AArch64),
macOS ARM64, and Windows x86-64.
Each platform uploads a conformance report. A final CI job requires complete
coverage and identical normalized observations across all four reports. This
platform gate must pass before claiming the tested SDK behavior matches across
these targets; the previously recorded 900-pair run by itself is not evidence
that every platform has passed.

Every portable feature family must explicitly reference one or more portable
contracts, every contract must map to a feature family, and all referenced case
IDs must exist. Every host-specific SDK declaration must also link to an
executable host-adapter behavioral contract. Together with passing all
differential cases across all six SDKs (`rust`, `python`, `typescript`, `csharp`,
`java`, `go`), this enforces `--require-surface-complete` end-to-end.

Regenerate the declaration snapshot with:

```bash
python3 sdks/conformance/public_api_inventory.py
```

This reflects Python public declarations, TypeScript declarations, exported C#
assembly members, Java public classes/members, and Go AST declarations into
[`public-api-surface.json`](public-api-surface.json). Stable declaration IDs
are classified in [`public-api-map.json`](public-api-map.json). A portable
mapping must name a Rust operation or feature family, one or more differential
contracts, error behavior, and side effects. A host-specific mapping must give
its reason and behavior. Regeneration fails on stale mapping IDs; SDK surface
completion fails while any current declaration is unmapped or unclassified.
`--require-surface-complete` regenerates both language inventories before
applying that gate.

The Rust workspace's exported declarations are inventoried separately from the
five language binding surfaces. First generate rustdoc JSON, then extract its declarations:

```bash
RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS='-Z unstable-options --output-format json' cargo doc --workspace --no-deps
python3 sdks/conformance/rust_public_api_inventory.py
```

The snapshot is [`rust-public-api-surface.json`](rust-public-api-surface.json).
Each Rust declaration is mapped in [`rust-public-api-map.json`](rust-public-api-map.json)
to portable contracts or an explicitly Rust-specific API with a reason. The
conformance tests also check that every top-level `agent.run` request field in
the Rust schema has a typed entry point in each SDK, accounting for deliberate
idiomatic aliases such as Python `instructions` for `system_prompt` and Java
`maxTokens` for `max_total_tokens`. This is a declaration-surface check; the
mock-model matrix provides behavioral evidence for the contracts and host-adapter
families linked below. The regenerated SDK inventory contains 6,490 declarations,
with zero unmapped. The Rust inventory enumerates 2,383 declarations across 13
crates, all mapped to portable contracts or explicitly Rust-specific APIs. The declared suite contains 157 cases and
942 SDK-case pairs across `rust`, `python`, `typescript`, `csharp`, `java`, and
`go`. The StorageConnector case covers connector-backed traces, spans, session messages, snapshot and
approval-resume CAS transitions, checkpoint digest tampering, and post-close
rejection. Unified durable workflow control flow is also exercised across all six SDKs. The
`workflow_fanout_conditional_loop_and_replay` case verifies declarative
conditional routing and bounded loops, deterministic map/parallel reducer
ordering, approval pause/resume replay without repeating completed callbacks,
and execution against SQLite and connector-backed persistence.
The suite also includes attached Rust ObjectTable and BlobTable text resolution and binary-reference
handling through tool dispatch, two-turn host-model callback tool dispatch and
request parity, completed-run checkpoint resume through both `run` and `stream`,
inherited source-register resolution scoped by `worker_id`, and persistence of
session messages through `session_id`. Host ContextStore conformance also
verifies that an explicitly stored null value remains present and that deletion
reports success in every SDK. Checkpoint cases exercise the public
RunnerCheckpointStore wrappers for get, flush, missing-record errors, and
successful uncertain-state reconciliation alongside completed-run resume. The
W3C trace-context contract verifies across all six SDKs that a supplied
`traceparent` is used as the persisted trace ID, that the agent-run root span
keeps the supplied parent span ID, that a model span is recorded under that
trace, and that malformed trace context is rejected before provider dispatch.
`coverage.portable_contract_inventory_complete` confirms all portable contracts,
feature families, binding API declarations, and Rust public declarations are
mapped and verified. The suite defines 65 portable contracts. The strict
`coverage.sdk_behavioral_identity_complete` gate requires the full six-SDK
matrix, completed ABI validation sweep, `portable_contract_inventory_complete`,
`host_adapter_contracts_complete`, zero host-specific declarations without a
linked behavioral contract, and zero unknown host contracts. A passing full
strict run must complete all 942 case-and-SDK pairs with zero execution errors
and `sdk_behavioral_identity_complete: true`; both SDK and Rust declaration
inventories must have zero unmapped items.

The strict gate also runs a generated ABI validation sweep over all 361
operations in the C ABI manifest, covering empty, null, array, string,
and unknown-field payloads plus wrong-type values for every typed top-level
request property in the 208 published request schemas. The latest full report
contains 2,574 validation probes per SDK. All six SDKs must return
the same normalized validation outcomes; missing schema entries, omitted
probes, or accepting a payload explicitly expected to be invalid fail the gate.
This exercises every operation name through the generic `abi.validate` route
and all published request-schema field boundaries. It does not execute every
operation's successful state transition; those are covered by the linked
behavioral cases and SDK-specific tests.

Rust `AgentBuilder::sandbox` and `sandbox_with_eval` are covered by an `ish-engine`
MockModel test that mounts the native sandbox `ToolBackend`, executes `read_file`,
and verifies evaluator mounting. The six-SDK sandbox case separately checks the
shared tool catalog and sandbox operations through each language adapter.

The HTTP policy contract verifies Rust-owned bind checks, request authorization,
body limits, accepted/rejected transfer framing, language-neutral route plans,
response status/body mappings, and SSE/NDJSON records through all six SDK
runners. Actual socket parsing and host HTTP server I/O remain a transport
boundary. The sandbox contract checks bounded filesystem behavior, network URL rejection,
ordinary process execution, process-sandbox mode, and a deterministic WASI
module execution through all six SDKs. A separate
speculative-prefetch case checks that the draft model sees only eligible
read-only tools, that its tool result reaches the primary model run, and that
tool-call and usage accounting are combined. The shared helper contract verifies
Rust-backed BM25 tokenization, document counts, search, environment
fingerprinting, and file-tool permission explanations. Network domain policy
checks are compared through Python's `NetworkPolicy` and the corresponding
`SecurityClient` methods in TypeScript, C#, and Java.

The literal-argument sanitization case exercises the shared Rust sanitizer
through a deterministic host policy callback in each binding. C# and Java use
their policy-aware run APIs for this case, matching Python and TypeScript.
The known-secret case verifies that each binding forwards per-agent secrets to
Rust and that the secret is masked in the tool observation before the next
model request; generated secret token IDs are normalized for comparison.
Separate attachment cases use each SDK's Rust-owned `SecretMasker` and
`DataPlanePolicy` API to prove handles reach the agent run and affect tool
dispatch consistently. Java now exposes `DataPlanePolicy.handle()` so the
object can be passed to `AgentRequest.dataPolicyHandle(...)`.
The sovereign-mode case verifies that explicit sovereign configuration enables
Rust secret detection and masks a credential-shaped tool observation in every
binding. A Rust engine test separately verifies that the same mode selects the
in-memory WAL logger and persists a completed trace with agent-run and model
spans. The logger is internal to the Rust runner, so this persistence detail is
verified at the engine boundary rather than read back through each SDK.

The separate `HostObjectTable` host-adapter case compares arbitrary object
identity, custom references, default lookups, deletion (including stored nulls),
counting, and clearing. These objects remain in the SDK process because an
arbitrary host object cannot be serialized through Rust; Python's existing
`ObjectTable` name remains as a compatibility alias for this behavior.

The host-subagent case verifies that each SDK advertises the same Rust-generated
`task` schema, normalizes arguments through Rust, and dispatches to a host child
callback with the same prompt and direct-return behavior. Python also exposes
the generic Rust operation entry point as `abi_invoke`, matching the other SDK
clients. A shared helper case checks matching success data and the same error
for an unknown operation across all six entrypoints.

The async-delegation case checks host callback scheduling, generated tool names,
job completion, invalid child registration, and durable claim, update, retry,
failure, cancellation, close, and reconciliation transitions across the six
SDKs.

The portable byte-oriented `ObjectTable` is Rust-backed in all six SDKs. Its
shared surface includes binary store/read, UTF-8 lookup, reference checks,
deletion, count, and clear operations. Python exposes it as
`NativeObjectTable`; TypeScript, C#, and Java expose it as `ObjectTable`.
Reading a missing reference returns `None` in Python and `null` in the other
bindings; invalid UTF-8 still returns no text from the UTF-8 lookup.

The shared Rust ABI operation inventory contains 361 operations. The Rust
schema catalog currently publishes schemas for 208; the remaining operations
are still available through generic invocation, while `abi.validate` reports
whether a schema exists for the selected operation.

## Run

From the repository root, build the Rust release library and the TypeScript
package, then invoke:

```bash
cargo build --release --locked -p ish-core
uv sync --locked --directory sdks/python --extra all --extra dev
(cd sdks/typescript && npm ci && npm run build && npm run build:native)
python3 sdks/conformance/run.py --sdk all --require-surface-complete
```

The runner automatically builds `sdks/conformance/rust/Cargo.toml` and `sdks/go/cmd/conformance` when needed
and compiles/runs the C# and Java conformance entry points. It requires Cargo,
Python SDK dependencies, Node.js, .NET 10, JDK 25/Maven, and Go 1.26+. It writes the most
recent machine-readable report to `sdks/conformance/last-results.json`.
`coverage.matrix_complete` means every declared case ran and matched in all
six SDKs (`rust`, `python`, `typescript`, `csharp`, `java`, `go`).
`coverage.portable_contract_inventory_complete` also requires every feature
family, binding API declaration, and Rust public declaration to be mapped or
classified. `coverage.sdk_behavioral_identity_complete` requires the full
six-SDK matrix, `portable_contract_inventory_complete`,
`host_adapter_contracts_complete`, and zero host-specific declarations lacking a
linked behavioral contract. The gate covers the declared fixtures and
public API inventories.

Targeted `--sdk` or `--case` runs are diagnostic
and are explicitly marked incomplete. Use `--require-complete` for all declared
case/SDK pairs or `--require-surface-complete` to enforce the full identity gate.
Run one adapter with `--sdk rust|python|typescript|csharp|java|go` while diagnosing a
failure; pass `--case CASE_ID` (repeatable) to narrow diagnosis. Release
sign-off requires `--sdk all --require-surface-complete` with no failures.
Set `ISH_CONFORMANCE_NATIVE_LIBRARY` when the Rust shared library is outside
the standard Cargo release output paths.

## Verify Rust registry packages locally

Before publishing Rust crates, verify each publishable workspace crate from
Cargo's isolated package context:

```bash
python3 sdks/conformance/check_rust_packages.py
```

The script orders crates by their internal dependency graph, supplies temporary
local Cargo patches for internal dependencies that are not yet in the registry,
and runs `cargo package` so each archive is built and checked. It never uploads
or publishes packages. This verifies the package manifests and isolated builds
against the current workspace source; a registry release still has to publish
internal crates in dependency order.

The release CI job packs both C# NuGet packages (`Ish.Harness` and the optional
`Ish.Harness.AspNetCore`) and installs them into a clean temporary .NET consumer.
That consumer calls the shared Rust library and exercises the ASP.NET Core health
route. The job also runs `mvn install`, then compiles and executes a temporary
Java consumer against the installed Maven artifact. These checks cover package
contents, dependency metadata, native loading, and real SDK operations.

## Comparison rule

The mock uses the same model name, provider, prompts, retry count, tool schema,
and scripted responses in each SDK. Temperature is omitted or explicitly set
identically. The default case checks Rust's `0.7` default for a model that
supports temperature; boundary cases check `0.0` and `2.0`. Lifecycle cases
verify before/after model mutations, before/after tool mutations, callback
order, and that a failing `before_model` hook prevents model dispatch.

The harness compares full captured provider request JSON, normalized ABI
schema-catalog fingerprints, state round-trip values, result content, callback
events, tool arguments/results, and side-effect counts. It compares stable
error categories and validates required cause text while retaining each SDK's
original error text in the report. Generated IDs and elapsed durations are not
projected as equivalence fields. Host-only Python object storage,
host callback scheduling, and raw HTTP parser behavior are separately
classified in the capability matrix; they are not evidence of portable contract
failure or proof of portable parity.

The deterministic cases include model option defaults and temperature bounds,
Rust's default prompt and retry behavior, minimum turns, nested JSON context
round trips carrying text, YAML, code, Markdown, and Unicode, token budget errors,
structured-output repair, artifact verification retries,
long-history compaction and its exact threshold, historical observation
tombstoning, the `nano` preset's Rust-owned defaults, repeated-tool circuit
breaking, lifecycle mutation/failure order, and tool dispatch. These cases
exercise fixed-usage cost accounting, progressive document search and bounded
line reads, and skill catalog search, activation, and capacity eviction, as well
as shared system-prompt assembly and cacheable-text block construction,
content-addressed object/blob round trips, LWW scratchpad merges, and structured
plan-state rendering plus an agent-driven plan-tool update round trip. The blob
case also verifies Rust's default 64 MiB cache budget and explicit zero and
maximum safe-integer overrides, rejects negative and unsafe capacities in all
six SDKs, and compares cache accounting, clearing, containment, file paths,
metadata, and reference handling (introduced in ABI 1.42). It caught that only Python exposed
the Rust cache and path controls; equivalent typed methods are now available
through the shared C ABI.
ABI 1.43 publishes request and response schemas for `memory.create` and
`memory.store`, including the Rust-owned default scope and explicit override.
The suite also checks AGENTS.md load/append/pitfall behavior, portable subagent
dispatch with child model overrides, direct return, nested dispatch,
source-data scoping, initialized context tools and a blackboard action,
memory tool writes and reads with matching tool-result serialization,
tool-input guardrail blocking, pollable event subscription/filtering and lag
metadata, and durable workflow approval pause, resume, and completed-step replay.
Provider wire contracts now also cover Chat Completions, Responses, Anthropic,
and Gemini; model-selected provider tool calls; explicit Responses request,
header, timeout, and cost-rate overrides; and cascade fallback and exhaustion.
The model-driven tool cases also execute Rust-backed skill search, read, and
activation in sequence, including reading a filesystem-backed reference file,
comparing the complete provider-visible tool schemas, messages, and exact
serialized results across SDKs. The reference read uses the shared `skills.get`
operation and optional `file_path` parameter (ABI 1.41). This check found and
fixed Python-only whitespace in the JSON tool results. The catalog-management
case also compares search-path load results (including repeated loads), file
listing and reading, Markdown parsing, and removal of present and absent skills.
This caught Python discarding the Rust load result and missing catalog wrappers;
the Python methods now call the same Rust operations as the other bindings. The
array fan-out case compares
provider-visible schemas and serialized results across SDKs. A multi-array
case checks both zip pairing and the six results from a 2-by-3 Cartesian
product; an explicit-limit case checks rejection before any child callback
runs. A separate invalid-strategy case verifies Rust returns the same
`SchemaValidationError` and the host callback never runs. The schema assertion also catches a Python tool declaration that says
array inputs to the model while typing each post-unfold callback value as a
scalar, so the Python conformance tool declares the full provider schema
explicitly. The single-array fan-out case verifies per-item execution. Python-
only `x-ish-unfoldable` metadata is retained for Rust dispatch but omitted from
provider-visible JSON schema. A large tool-output
case verifies the explicit auto-virtualization threshold and shared `$DATA`
reference handoff through the Rust BlobTable.
They do not yet cover every option, operation, provider, persistence adapter,
or input boundary in the inventory. Coverage metadata makes this limitation
visible: passing the declared matrix does not mean exact functional identity.

This is a growing conformance suite, not proof that every one of the Rust ABI's
operations has been behaviorally exhausted. Add a shared case and expected
contract before claiming parity for an uncovered feature family.

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.
