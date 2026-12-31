# Cross-SDK differential conformance

This harness runs shared portable agent contracts against all six SDKs:
Rust (`sdks/conformance/rust`), Python, TypeScript, C# (`sdks/csharp/conformance`), Java (`sdks/java/conformance`), and Go (`sdks/go/cmd/conformance`). The C#, Java and Go runners are plain source inside the generated SDKs' directories; `run.py` builds and runs them for `--sdk csharp`, `--sdk java` and `--sdk go`.
Each test case gets a fresh local OpenAI-compatible mock server, and all six runners exercise
the same Rust core engine (`ish-core` shared library and C ABI). The runner
captures the actual model request and checks each binding's visible result,
lifecycle effects, and tool effects.

Every case in `cases.json` declares its `level`: `sdk` (the default level of the suite: the case runs in all six SDKs
through the shared core, and `sdks`, when written, lists all six) or `rust` (a `rust_tests` case: Rust acceptance tests of
engine or tools semantics with no SDK-visible surface; the case lists `sdks: ["rust"]` and runs in the Rust runner alone,
and no other kind of case may be level `rust`). A case
may name the release items it proves in `items`; [`release-items.json`](release-items.json) lists the changes of the
current release that are gates (the A-F items of the plan's acceptance index), and
`check_conformance_coverage.py` fails on a case without a level, on a `rust` case that lists any other SDK or is not a
`rust_tests` case, on an `sdk` case that skips an SDK, and on a release item that no case names.

The machine-readable contract and scope classification are in
[`capabilities.json`](capabilities.json); deterministic inputs and expected
outputs are in [`cases.json`](cases.json). The runner fails if an SDK cannot be
run, if an expectation fails, or if SDK observations differ. Missing runtimes
are not treated as skips.

## Parts

The suite can run in parts at the same time, on separate machines, split by case: each part runs its cases in every SDK, so no SDK and case pair
is run twice or left out. `shards.py` gives each part its cases.

- `parity.yml` does it on separate runners (four parts, three on macOS): `--gates-only DIR` runs the gates, `--part I/N`
  runs one part, and `--merge part-1.json ... --expect-parts N --gates-from DIR` judges them as one run. The merge fails on
  a part that is missing or given twice, on a pair that did not run or ran twice, and compares the SDKs again itself.

## Native platform coverage

The CI workflow (`ci.yml`) runs each SDK's own test suite on four native targets: Linux x86-64, Linux ARM64
(AArch64), macOS ARM64, and Windows x86-64. Its `conformance` job also runs this suite, by calling `parity.yml`
(`run.py --sdk all --require-surface-complete` on the same four targets), on every push to `main` and on manual runs,
not on pull requests. `parity.yml` can also be started by hand and runs weekly. `release-all.yml` does not run the suite
again: it publishes only from a CI run in which the four platform jobs and the comparison of their reports succeeded.
Each platform uploads a conformance report, and the last job of `parity.yml` requires complete coverage and identical
normalized observations across all four reports. That platform comparison must pass before claiming the tested SDK
behavior matches across these targets; a single run on one system by itself is not evidence that every platform has
passed.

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
[`public-api-surface.json`](public-api-surface.json). The six API locks
(`sdks/generator/api/*.txt`) are the declaration inventory. A portable
mapping must name a Rust operation or feature family, one or more differential
contracts, error behavior, and side effects. A host-specific mapping must give
its reason and behavior. Regeneration fails on stale mapping IDs; SDK surface
completion fails while any current declaration is unmapped or unclassified.
`--require-surface-complete` regenerates both language inventories before
applying that gate.

The Rust workspace's exported declarations are inventoried separately from the
five language binding surfaces. First generate rustdoc JSON, then extract its declarations:

```bash
CARGO_TARGET_DIR=target/rustdoc-json RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS='-Z unstable-options --output-format json' cargo doc --workspace --no-deps
python3 sdks/conformance/rust_public_api_inventory.py
```

The snapshot is [`rust-public-api-surface.json`](rust-public-api-surface.json).
Each Rust declaration is classified in [`rust-public-api-map.json`](rust-public-api-map.json),
derived by `rust_api_links.py` and never edited by hand: portable, linked to the
described API entry it implements (operation, operation group, class, type,
member, error class or runtime primitive of `sdks/generator/describe/api.json`),
which the conformance run must have reached in all six SDKs; or rust-specific,
with an approved reason id from [`rust-public-api-rules.json`](rust-public-api-rules.json)
that is tied to crates, item kinds and modules. `rust_public_api_inventory.py --check`
verifies the committed files without rustdoc: it compares them with each other, so it does not see a declaration
added to or removed from the crates since. `parity.yml` (Linux x86-64) does: its run regenerates them, and
`--compare-committed` fails on any declaration, trait impl of a type, count or classification that differs from the committed files (not on a moved
line) and hands out the regenerated files as the artifact `ish-rust-public-api-inventory`. The output depends on the system (`cfg` items) and on the toolchain, so regenerate them on
Linux x86-64 with the version of `RUST_TOOLCHAIN` in `parity.yml`. The
conformance tests also check that every top-level `agent.run` request field in
the Rust schema has a typed entry point in each SDK, under the same name in the
language's spelling (`max_total_tokens`, `MaxTotalTokens`, `withMaxTotalTokens`). This is a declaration-surface check; the
mock-model matrix provides behavioral evidence for the contracts and host-adapter
families linked below. The SDK inventory (`public-api-surface.json`) is read from the API locks of all six
SDKs: 72,624 declarations (python 9,551, typescript 7,881, go 10,207, csharp 9,133, java 20,096, rust 15,756). The Rust inventory (`capabilities.json` `rust_public_api_inventory`) counts the declarations by crate and classification; every one is linked or carries an approved reason. The declared suite contains 493 cases (463 at level `sdk`, 30
`rust_tests` cases at level `rust`) and 2,808 SDK-case pairs (each `sdk` case in all six of `rust`, `python`,
`typescript`, `csharp`, `java` and `go`, each `rust` case in Rust alone); the Rust inventory
(`rust-public-api-surface.json`) holds 21,005 public declarations of 13 workspace crates. Six cases pin the Rust-owned error, callback, stream and cancellation contract in every SDK: a host tool
that raises the SDK's ApprovalRequired error ends the run with `approval_required` and Rust's text; one Rust pull stream
(lazy start, verbatim events, cancel-and-wait early stop); one cancel code (`stream_cancelled`) that also reaches the
running host callback; Rust-raised pending workflow approvals; a cancellable event-bus wait; exact big integers and
Rust's NaN rejection. Failed `basic` steps also record the error's code and catalogue type. The StorageConnector case covers connector-backed traces, spans, session messages, snapshot and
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
strict run must complete all 1,924 case-and-SDK pairs with zero execution errors
and `sdk_behavioral_identity_complete: true`; both SDK and Rust declaration
inventories must have zero unmapped items.

The strict gate also runs a generated ABI validation sweep over all 531
operations in the C ABI manifest, covering empty, null, array, string,
and unknown-field payloads plus wrong-type values for every typed top-level
request property in the 531 published request schemas. The 2026-12-04 historical full report
recorded 2,574 validation probes per SDK; the probe total depends on the ABI
manifest and schema catalog, so use the generated report for the current total. All six SDKs must return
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
checks call the shared `security.check_domain` operation through each SDK
binding, without a Python-only policy wrapper.

The literal-argument sanitization case exercises the shared Rust sanitizer
through a deterministic host policy callback in each binding. C# and Java use
their policy-aware run APIs for this case, matching Python and TypeScript.
The known-secret case verifies that each binding forwards per-agent secrets to
Rust and that the secret is masked in the tool observation before the next
model request; generated secret token IDs are normalized for comparison.
Separate attachment cases use each SDK's Rust-owned `SecretMasker` and
`DataPlanePolicy` API to prove handles reach the agent run and affect tool
dispatch consistently. The agent takes the object itself, in Java with
`Agent.withDataPlanePolicy(policy)`.
The sovereign-mode case verifies that explicit sovereign configuration enables
Rust secret detection and masks a credential-shaped tool observation in every
binding. A Rust engine test separately verifies that the same mode selects the
in-memory WAL logger and persists a completed trace with agent-run and model
spans. The logger is internal to the Rust runner, so this persistence detail is
verified at the engine boundary rather than read back through each SDK.

The host-subagent case verifies that each SDK advertises the same Rust-generated
`task` schema, normalizes arguments through Rust, and dispatches to a host child
callback with the same prompt and direct-return behavior. A shared helper case
checks matching success data and the same error for an unknown operation across
all six SDKs.

`Fleet` is available across the SDKs as a thin host-scheduler
adapter over Rust-owned tool schemas, job actions, state transitions, and result
formatting. The host adapter invokes the registered subagent callback and
schedules it using the host runtime; Rust plans the action and owns the durable
job state.

The portable byte-oriented `ObjectTable` is Rust-backed in all six SDKs. Its
shared surface includes binary store/read, UTF-8 lookup, reference checks,
deletion, count, and clear operations, under the same name in every SDK.
Reading a missing reference returns `None` in Python and `null` in the other
bindings; invalid UTF-8 still returns no text from the UTF-8 lookup.

Every operation in the shared Rust ABI inventory (`sdks/c/abi/operations.json`)
has a published request and response schema; `abi.validate` checks a payload
against the selected operation's request schema.

## Run

From the repository root, generate the SDKs (their sources are not committed),
build the Rust release library and the TypeScript package, then invoke:

```bash
python3 sdks/generator/generate.py
cargo build --release --locked -p ish-core
uv sync --locked --directory sdks/python --extra dev
(cd sdks/typescript && npm ci && npm run build && npm run build:native)
python3 sdks/conformance/run.py --sdk all --require-surface-complete
```

The runner automatically builds `sdks/conformance/rust/Cargo.toml` and `sdks/go/cmd/conformance` when needed
and compiles/runs the C# (`sdks/csharp/conformance`) and Java (`sdks/java/conformance`) conformance entry points. It requires Cargo,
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
Set `ISH_NATIVE_LIBRARY` when the Rust shared library is outside
the standard Cargo release output paths.

The tour runners in `sdks/conformance/tour/` (one per language) run the program of
[`docs/design/simple-api-tour.md`](https://github.com/ish-harness/ish-harness/blob/main/docs/design/simple-api-tour.md)
for their language, which uses every public symbol of the SDK, and the outputs of the six must be identical.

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

Then use the archives as a user of the registry would:

```bash
python3 sdks/conformance/check_crate_install.py
```

It packs every publishable crate, extracts the archives, installs `ish` from them with `cargo install`, lets that `ish`
run a task in which a stub model on the loopback address calls `bash` once, and builds and runs a program that uses
`ish-harness`. A file missing from an archive fails it, and so does a command that did not run or did not run under the
job supervisor the binary carries. It needs several GB of disk; `--target-dir` says where.

The install is what the documentation tells users to type, `cargo install ish-cli`, so it is not `--locked`: Cargo takes
the newest compatible version of every dependency, and a new release of one that breaks the build fails the check. The
`ISH_*` variables of the calling environment are removed first, because `ISH_PORTABLE_SUPERVISOR=1`, which CI sets,
builds another job supervisor than a user gets. The program that uses `ish-harness` starts from this workspace's
`Cargo.lock`.

## Check which addresses ish contacts

```bash
cargo build -p ish-cli
python3 sdks/conformance/check_network_isolation.py --ish target/debug/ish
```

On Linux, it runs `ish run` and `ish code run` against a stub model in a network namespace of its own and records every
packet, over IPv4 and IPv6. Any address other than the model's fails it, a DNS lookup included, and the failure names the
process that sent the packet when its socket is still open, else the processes that ran at that moment. Before the runs,
the check sends one TCP and one UDP packet over each IP version and requires that they are recorded. Where no way
to get a namespace (`unshare`, or `unshare` through `sudo`) allows all of this, it exits 3 and says `NOT CHECKED`; it never
passes unchecked.

It does not cover:

- IPv6 on a system without it. Connecting over IPv6 must then fail, and the last line says `no IPv6 connection can be
  opened here`; an attempt of `ish` fails too, but is not reported.
- Unix sockets: they send no packets, so a connection to a local daemon is not seen.
- `ish code serve-acp`, signing in (`ish code login`) and the terminal interface: only the two headless commands run.
- The released binary: CI checks the debug build of the same commit, not the static archive a release publishes.
- macOS and Windows, where the check exits 3.

## Check the packed NuGet and Maven packages

The release CI job packs the C# NuGet package (`Ish.Harness`) and installs it into
a clean temporary .NET consumer. That consumer calls the shared Rust library and
exercises the health route of `AgentHttpServer` (the Rust HTTP server). The job also runs `mvn install`, then compiles and executes a temporary
Java consumer against the installed Maven artifact. These checks cover package
contents, dependency metadata, native loading, and real SDK operations.

## Pre-release gate for the sibling repositories

`verify_siblings.py` type-checks and runs every example and every docs snippet against packages built from this tree, before the
release is published. It is a local release step, not a CI job:

```bash
python3 sdks/conformance/verify_siblings.py \
  --examples ../ish-examples --site ../ish-harness.github.io --code ../ish-code
```

The checkouts are only read. The script copies this tree to a scratch directory, runs the generator and builds `libish_core`,
then builds the six local packages the way the release does: the Python wheel (`build_wheel.py`), the npm tarball
(`npm pack`), the NuGet package (`dotnet pack`), the Maven artifact (`mvn install` into a private repository), the Go modules
(replace directives onto the generated `sdks/go` and its per-platform library module) and the Rust crates
(`[patch.crates-io]`). NuGet, Maven, npm, Go and uv caches live in the scratch directory and the NuGet source is cleared down to
the local package, so a stale package in `~/.nuget`, `~/.m2` or a registry cache cannot decide a result. Cargo keeps its
registry cache for immutable crates.io downloads; the ish crates always come from the scratch copy of this tree.

Then, with the sibling copies pointed at those packages:

- `ish-examples`: pyright, `tsc --checkJs`, `go vet`, `dotnet build -warnaserror`, `javac -Xlint:all -Werror` and
  `cargo clippy -D warnings`; then all 11 examples in all six languages with `ISH_NATIVE_LIBRARY` unset. Each language's stdout
  must equal Python's byte for byte, the exit status must be 0 and stderr empty.
- `ish-harness.github.io`: every fenced Python, TypeScript, Rust, Go, C# and Java block of `docs/` (not `versioned_docs/`) gets
  the same static checks and runs against a scripted OpenAI-compatible endpoint. A line `{/* ish:no-run: reason */}` directly
  before a fence compiles the block without running it; `{/* ish:no-check: reason */}` skips it. Then `npm ci`,
  `npm run typecheck` and `npm run build` (broken links fail the build).
- `ish-code`: the links of its Markdown files (files and headings of the checkout, of this tree and of the docs site) and its
  install text (crates, scripts, `ISH_*` variables, release version and Rust version must be this tree's; the README must say how
  to install `ish`). This part reads files only; with `--code` alone nothing is built, and a docs site link needs `--site`.

A per-repository, per-language PASS/FAIL table is printed and the exit status is non-zero on any failure; every command's output
is kept under `<work>/logs`. Needs `uv`, `npm`, `go`, `dotnet`, `mvn`, JDK 25 (`JAVA_HOME`) and `cargo`; pyright and tsc are
installed (pinned) into the scratch directory.

## The job supervisor of installed packages

`check_packaged_supervisor.py` (Linux) builds each SDK's package, installs it into an empty consumer and has a session start a background
job. The job must run under the supervisor the package carries, and end when the session closes.

| Run | How | What must hold |
|---|---|---|
| A | as installed | the supervisor runs from its memory file |
| B | a seccomp filter refuses `memfd_create` | the supervisor runs from the verified file in the cache folder |
| `--break supervisor` | `ISH_JOB_SUPERVISOR` names a program that is none | every cell fails, exit status 1 |

```bash
python3 sdks/conformance/check_packaged_supervisor.py --library target/release/libish_core.so
```

The CI job `packaged-supervisor` runs it on x86-64 and arm64 with the library that job `native-c-abi` built, then once more with
`--break supervisor`.

## Sessions through their three entry points

A case of the kind `session_entries` runs each of its `rows` in a session of its own through the SDK's session, `serve_http` and
`serve_acp`. `session_entries.py` is the client of all three; the runners only start the entry point. The three event logs must be
gapless and equal, and so must the number of model requests; `expected.rows` holds the one result. The module's docstring describes the
members of a row and its steps. The ACP server of the rows with the option `settings_files` is started with it (`serve_acp`), and the other
rows have one without. A case with `tools` gives the agent functions of its own; its rows also hold the calls that reached a
function and the tools the model was offered. This module is the only HTTP and ACP client of session cases: the kind `session_functions` drives the
SDK's session alone. A new event kind or control is one more row, and `tests/test_session_entries.py` fails while an event
kind of the core has none.

## Rust acceptance cases and wall-clock members

A case of kind `rust_tests` (level `rust`) names Rust tests, not SDK calls: `package`, an optional `target` (a file under `tests/`; none means
the library's own tests), optional `features`, and the exact test names. `run.py` runs `cargo test ... -- --exact` for them and requires every
named test to pass; `check_conformance_coverage.py` requires every named test to exist as a `#[test]` or `#[tokio::test]` function in that
package, `expected.passed` to list exactly the named tests, and each `expected.codes` literal to appear as `"code"` in the source file of a named
test. Those `codes` do not count for the rule that every error code is asserted: only an SDK-level case shows the six SDKs decoding a code
into their typed error. Release items whose behaviour lives inside Rust and cannot be reached by an SDK (the loop, the wire, the coding tools,
the event log) are asserted this way; everything an SDK can reach is asserted through SDK-level cases.

A suite may carry `platforms`, a list of `linux`, `macos` and `windows`, for tests the source compiles for some systems only (`#[cfg(unix)]`,
`#[cfg(windows)]`, `#[cfg(target_os = ...)]`, on the function, an enclosing `mod` or the file): process groups, `setsid` and cgroups exist on Unix
only, Job Objects on Windows only. It is never a way to skip a test:

- `check_conformance_coverage.py` evaluates the source's `cfg` attributes for each of the three systems and requires `platforms` to be exactly the
  systems the test is compiled for (absent: all three), so a suite cannot name fewer systems than a test runs on, or more.
- On a listed system `run.py` runs the test and fails if it does not run or does not pass.
- On an unlisted system `run.py` runs the suite's test binary with `--list` and fails if a named test is in it: the test must be absent, not
  skipped. The tests that are not applicable are printed (`NOT APPLICABLE on windows: ...`). The observation compared across platforms is the
  same on every system (each test either passed or was proved absent).

A behaviour both families have is one test that runs everywhere, written portably (Git for Windows' bash on Windows); where Windows does the
same job another way (a Job Object instead of a process group), the Windows counterpart is a test of its own in a suite for `windows`.

`mock_script` entries answer a streaming request as the provider's own stream frames (chat, responses, anthropic, gemini) and a non-streaming
one as JSON, so a case writes its reply once. An entry with `match` answers the requests that contain its text; with
`times` it answers that many of them, and the next one goes to the entries after it. `trace_subsequence` lists operations that must appear, in that order, in the operation trace
Rust wrote (`ISH_ABI_TRACE_FILE`): it asserts what Rust itself saw (eager construction), not what the SDK says it did. In an
`operation_sequence` step, `payload_on.<system>` holds the payload members that differ on that system (a command for `cmd.exe`). In an
`operation_sequence` answer, a `latency_ms` member that is a non-negative number is compared as `"<non-negative number>"`; a missing, null or
negative one still fails. `tool_error_code` asserts the catalogue type of a tool error through its error code.

### The typed send

Java, Rust, Go and C# build the SDK's typed request from a step's payload, send that, and read the answer as the SDK's response
type. Python and TypeScript hand the payload to the SDK's own method, which writes all of it.

The rule of the four, one and the same in each:

- A member the SDK fills itself (a handle, a registered handler's name, an object given as such) comes from the payload.
- A member the request type declares and loses fails the run, unless it is null or a plain member at its empty value.
- An answer the response type cannot read fails the run.
- A request cannot hold a payload that the request type cannot read, that names a member the type does not declare, or, on a
  step that expects an error, that leaves out what the typed request would not: a required member (the type writes a value of
  its own), a null or an empty value. This is decided before anything is sent. A step that expects an error, or has
  `as_written_if_unholdable` (a success the request cannot express, such as a whole number written as a float), then sends
  the payload as written: the refusal, or the answer, is Rust's. No other failure does that.
- An `agent.run` step (not `raw`) goes as Python's runner sends it, whether or not it expects an error. A payload that is no
  object is refused by Rust's reading of it. The typed request carries a payload only when it surely holds it: the prompt is
  text, every other member is a run option whose value has the member's type, and there is no tool or workflow descriptor. An
  absent payload is `{}` and a null option is left unset. Every other payload is written as it is (no member renamed): layered
  (`agent.request.layer`), composed with its descriptors and run through the completion entry point. TypeScript does the same.

The C# and Java runners check these at their start; Go's are tests of `./cmd/conformance`, and Rust's are tests of the runner
crate (`cargo test --manifest-path sdks/conformance/rust/Cargo.toml`), whose release build aborts on a panic. `sdks/go/cmd/conformance/request_members_test.go` and
`sdks/csharp/tests/RequestMembersTests.cs` fill every member of every operation's request type and compare what the SDK's codec
writes with what was set. A step with `raw: true` goes to Rust as written, below the typed request, in every runner: use it only
where no SDK's typed call can carry what the step asks about.

A `socket_exchange` step sends a raw HTTP request. `request` is a text, or a list of parts that are joined, so that a part can be a `$ref`
or `$env`. `body` is a list of parts too: the runner adds its `Content-Length`. With `contains`, the answer holds those of the listed texts
that are in the response, in place of the whole response.

A step with `poll_seconds` is tried every 20 ms until it has the expected kind of outcome (a success or an error). The runner writes the
rows `~poll` and `~polled` into the trace around the tries, and the request comparison counts them as one call: at least one try, all of
them the same request, the last one answered as expected. Marks around any other step fail, and a call outside a poll keeps its exact count.

`expected.minimum_seconds_between_requests` is the least time between two model requests, measured at the mock model. It is a lower bound
only, because a retry adds jitter and a slow machine adds more. `expected_on.<system>` replaces values that differ on one system by design;
a path names members and, in a list, the number of an item (`rows/end_job/shown/0/1/signal`).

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

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface. The `control_plane_lifecycle` case starts it through `control_plane.start` on port 0 in all six SDKs, reads its status, stops it (twice) and rejects an invalid port.

## Keeping SDK behaviour in Rust: the enforcement stack

Each layer closes a gap the previous one leaves open. All of them must stay green.

| Layer | Gate | What it proves |
| --- | --- | --- |
| Generated SDKs | `generated_sdks.py` (called by the gates below), `sdks/generator/check_generated.py` | All six SDKs (Python, TypeScript, Go, C#, Java and the Rust crate `ish-harness`) are produced by `sdks/generator` from Rust-owned specs and the one description `describe/api.json`: generated output equals generator output (only `sdks/go/README.md` and the API locks are committed), every source file carries the generated banner, no kernel spells an operation name, and each SDK's operation table equals the Rust manifest. A banner proves nothing about what the code does: the hard cap below does. |
| Hand-written code | `check_generated.py` (`HAND_WRITTEN_CAP`), `check_sdk_size_budget.py` | Every SDK's hand-written code, the kernels included (the loaders and bindings are generated too) and every declared glue line (counted alike by `check_glue.py`; `glue.json` is empty), is at most `HAND_WRITTEN_CAP` (0) counted lines. The cap is a constant in code, not a budget file; the budget file can only sit at or below it. Because every SDK file is generated, that count is 0 by construction: the text the files are generated from (the runtime templates of `sdks/generator/emit/<sdk>/` and the emitter modules `emit/*.py`) is counted by the same rule and held to the numbers recorded under `hand_written` in `sdk_size_budget.json`, a ratchet that `--update` only lowers. |
| Same rules, six SDKs | `check_wrapper_only.py` | One implementation (tree-sitter) over every non-test source file of Python, TypeScript, Go, C#, Java and Rust (the crate `ish-harness`): no callable (public, private, nested, anonymous; kernel and generated files included) above 3 branches (`&&`, `\|\|`, `??`, switch cases and guards all count), no SDK-worded error, no timer/regex/path-traversal/retry primitive, no written module state. `wrapper_allowlist.json` has one entry per plumbing callable of a kernel/native file, with a category from the fixed list, a reason and a pinned branch count; entries naming a missing symbol or file, a category outside the list, a non-plumbing file or a callable within budget fail. |
| Generated names | `check_sdk_ops_generated.py`, `generated_sdks.py` | Every SDK names exactly the operations of `operations.json` (no invented name, the same unreached set everywhere) and reaches the native call; every file is generated. |
| Same signatures | `check_sdk_signature_parity.py` (model: `sdk_signature_model.py`) | From the six API locks (Rust's from the rustdoc inventory of what `ish-harness` re-exports): every public type, member, parameter (name, type category, required/optional), result, blocking and async form, enum shape (open string value), stream API (iterate, async iterate, `result`, `close`), `Tool` and `AsyncTool` kinds and error class (one per code of `error-codes.json`, single IshError base) is identical. Only casing, the async primitive and the cancellation primitive differ (`ALLOWED` in the model). No allowlist. |
| UI contract | `ui_contract.py --check` | `docs/ui-contract.md` has every session operation, HTTP route, ACP method, client capability, event kind and error code of the core, in all three forms. The ACP form of each event is `crates/ish-data-plane/src/acp/contract.json`, which a test of that crate compares with the mapper. |
| One feature set | `check_sdk_feature_parity.py`, `sdks/generator/surface/surface.json` | Every public declaration maps to one feature of the canonical surface and every feature exists in all six SDKs with its call forms and option names (no option is exempt as "SDK-filled"; iteration and enum protocol are compared). Types, optionality and arity are `check_sdk_signature_parity.py`'s. |
| Whole surface inventoried | `public_api_inventory.py`, `check_conformance_coverage.py` | `public-api-surface.json` inventories all six SDKs (Go, C#, Java and Rust from the API locks, Python and TypeScript also in detail), and the inventory must match the locks. |
| Reachability | `check_operation_coverage.py` | Every ABI operation is named by every SDK (by a generated typed method in Go, C# and Java), or is `rust_internal` with a written reason. |
| One name per thing | `check_no_deprecated_names.py` | No public name of the Rust crates, the C header or an SDK is marked deprecated or exported under a second name, and no source, schema or manifest under `crates/` or `sdks/`, tests included, holds a deprecation marker. It has no allowlist and leaves out no file. |
| Operations not built yet | `check_pending_items.py` | `pending_items.json` lists the operations that answer `unavailable` with `details.reason` `not_built`. Each one must exist in `operations.json`; the list exempts nothing from any other gate. |
| Call paths | `check_source_ownership.py` | Each public Python/TypeScript callable traces to a Rust path. |
| Conformance suite | `check_conformance_coverage.py` | Every `sdk` case runs in all six SDKs and only a `rust_tests` case runs in Rust alone, every error code of `error-codes.json` is asserted by an `sdk` level case (the `codes` of a `rust_tests` case do not count), every capability family declares its `scope` and `differential_status` and a `covered` one names existing cases, `operation_exposure.json` has no `untested`/exception entries and its `rust_internal` reasons name functions, not line numbers, the committed matrix shows all six SDKs reaching every non-internal operation, and `operation-differential.json` is empty. The suite itself (`run.py --sdk all --require-surface-complete`) runs in `parity.yml` only, not in `ci.yml` or `release-all.yml`. |
| Dynamic reach | `run.py` + `operation_exercise.py` | The Rust dispatcher's own trace (`ISH_ABI_TRACE_FILE`) shows each SDK reached each operation in a conformance case. An SDK's own unit-test traces do not count. Every SDK must send Rust the same requests for a case (same keys, same masked values, same number of calls), and the cross-SDK comparison of a case includes `error_message`. |
| Closed responses | `check_response_schemas.py` | Every successful response Rust returned validates against its closed response schema. `ci.yml` checks the responses of the Python unit tests; `parity.yml` checks those of the full suite with `--require-all` (Linux x86-64), which also fails when an operation has no successful response. |
| Fault injection | `check_wrapper_fault_injection.py` | With `ISH_ABI_FAULT_INJECT=<op>` Rust fails that operation; the case must then fail. A survivor means the SDK computed the result itself. `fault_injection_survivors.json` may only shrink. |

`operation-differential.json` (written by `run.py`) lists operations whose requests differ between SDKs for the same case. It must be empty: `run.py` fails on any difference and `check_conformance_coverage.py` fails on a non-empty file. A difference means a runner or a wrapper adds, drops, rewrites, retries or batches input.

`parity.yml` runs the whole suite on linux-x86_64, linux-aarch64, macOS and Windows and compares the reports: from `ci.yml` on every push to `main` and on manual runs (not on pull requests), weekly, and when started by hand. `release-all.yml` requires all five jobs to have passed in the CI run it releases from.

Rust is the sixth SDK: the crate `ish-harness` is generated from the same surface as the other five, so signature parity, the generated-banner check and the feature checks cover it like the rest; its hand-written lines (any `crates/ish-harness/src` line without the generated banner) count against the same cap.

The public surface itself is held by two more gates. `check_design_surface.py` requires the generated Python API lock (`sdks/generator/api/python.txt`) to equal the "After" column of the current release's design document, `docs/design/0.2.1-before-after.md` (sections 5 and 6), row by row (`docs/design/simple-api-before-after.md`, the 0.2.0 document, is parsed by the same rules with `--doc`); `tests/test_check_design_surface.py` runs it on the committed lock. The six tour programs in `tour/` (one runner per language) use every public symbol of `docs/design/simple-api-tour.md` against local stand-ins for everything external (a scripted chat-completions model, a stdio MCP fixture, local URLs, a temporary directory for every path), so the tour document stays as written and no SDK carries a test hook.

Adding a Rust operation: update Rust, say in the description (`sdks/c/abi/facades.json`, `sdks/generator/describe/*`) which class exposes it or that it is internal, run `sdks/generator/generate.py` (every SDK gains it; nothing is written by hand), add a conformance case, and delete any `untested` entry it resolves.

## Closed operation ledger and Python tracing

`operation_exposure.json` has no `untested` entries and no per-SDK exceptions, and the gates reject new ones: every ABI
operation must be reached by a conformance case in all six SDKs (an SDK's own unit tests do not count) or be
`rust_internal` (`internal:` or `abi_only:`).

Python reaches Rust only through `ish_ffi_call` and the completion entry points of the C ABI (its
native layer is generated by `sdks/generator`), so every Python call is traced
by the dispatcher into `ISH_ABI_TRACE_FILE` like any other SDK's.

## Result-mutation check

The hooks of this check and of the fault injection are compiled in only with ish-core's cargo feature `abi-mutation-hook`, never in a
released library: the scripts build that library themselves, into `target/abi-hooks` (`hooked_library.py`), and
`scripts/build_native_library.py check` refuses a library that holds a hook.

`check_wrapper_fault_injection.py TRACE.json --mutate` sets `ISH_ABI_MUTATE=<op>`, which makes the Rust
dispatcher return a poisoned success (strings replaced, numbers shifted, booleans flipped). A conformance
case that still passes means the SDK did not use Rust's data for that operation. Responses with nothing to
poison, and acknowledgements (booleans only) that no case observes, are reported as vacuous; `parity.yml` keeps the pairs no case or unit test poisons as the artifact
`ish-mutation-vacuous-<platform>`, on every platform. `mutation_survivors.json` is a ratchet: new survivors
fail, fixed ones must be removed, and each carries a reviewed reason.
Closing the list means tightening the cases that do not observe a response.
