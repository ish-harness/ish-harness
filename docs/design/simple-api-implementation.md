# Implementation path: the simple API in 0.2.0

Companion to [the simple API proposal](simple-agent-api.md). It turns the decided design (D1–D18) into an ordered set of
changes that ship together as 0.2.0. The target surface is fixed by three documents, which this plan treats as the
acceptance specification:

- [simple-agent-api.md](simple-agent-api.md): rules 1–27 and the review record (6.8–6.13);
- [simple-api-before-after.md](simple-api-before-after.md): every public symbol of 0.1.8 and what it becomes;
- [simple-api-tour.md](simple-api-tour.md): one program per language that uses every public symbol.

Nothing here adds to the design. Where implementation found a fact the design did not account for, it is listed in
section 1 with a resolution.

## 1. Findings that shape the plan

| # | Finding | Consequence |
|---|---|---|
| F1 | crates.io accepts a crate only if every dependency is published. `ish-harness` depends on `ish-core`, which depends on ten internal crates (`ish-caps`, `ish-context`, `ish-data-plane`, `ish-engine`, `ish-eval`, `ish-models`, `ish-server`, `ish-storage`, `ish-testkit`, `ish-workflows`). `publish = false` on them alone would make `ish-harness` unpublishable. | Phase 4 makes `ish-harness` the one published crate by moving the runtime into it as private modules; rule 22 records this. |
| F2 | Operations do not take a client. The kernels call `ish_ffi_client_open` once and `ish_ffi_client_require_open` before each call (`crates/ish-core/src/ffi/c_api.rs`); a client owns no handles. | Removing the client is a kernel change plus deleting three C ABI entry points; the ABI version moves from `0x0004_0000` to `0x0005_0000`. Both land in one slice (S1), so no SDK ever calls a deleted entry point. |
| F3 | The SDKs, kernels included, are generated (`HAND_WRITTEN_CAP = 0` in `sdks/generator/check_generated.py`); library loading lives in the emitters (`emit/*_native*.py`, `targets/native_library.py`). | Every SDK change is a generator change. No SDK source is edited by hand. |
| F4 | Generated SDK code is not committed; CI regenerates first. A change in Rust, the description or an emitter changes all six SDKs at once, and the conformance cases, SDK tests, API locks and README quick starts must move with it. | The surface work is cut into vertical slices (section 3, phase 1): each slice changes Rust, the description, all six emitters and every test and lock it affects in one pull request, so CI is green after every slice. |
| F5 | The tour has never been compiled. | Phase 0 turns the six tour programs into compile-and-run tests in report mode; they become the end-to-end acceptance gate. |

## 2. How the work is organised

- **One integration branch, `release/0.2.0`.** `main` stays the 0.1.8 line, so a 0.1.9 fix remains possible while the
  surface is half-way. Each slice is one pull request into `release/0.2.0`, and every pull request keeps the full CI
  green (all `AGENTS.md` build and test commands). `release/0.2.0` merges into `main` once, at the release.
- **Vertical slices, not layers.** A slice takes one rule (or one tightly coupled group of rules) from Rust through the
  language-neutral description (`sdks/c/abi/facades.json`, `sdks/generator/describe/runtime.json`, `describe/build.py`,
  `sdks/c/scripts/check_facades.py`) and the six emitters (`sdks/generator/emit/`), and in the same pull request updates
  `sdks/conformance/cases.json`, the SDK unit tests, the generated tests, the six API locks (`api_lock.py --update`,
  reviewed against the before/after list) and any README quick start the slice changes.
- **Generated, never hand-written.** Rust owns behaviour; the description and the Rust schemas own shape; the emitters
  own spelling. `glue.json` stays empty and the hand-written cap stays 0.
- **The design documents are the test.** Two checks are added in phase 0 and run on every pull request:
  1. `sdks/conformance/check_design_surface.py`: the generated Python API lock must equal the "After" column of
     `simple-api-before-after.md` sections 5 and 6, row by row. It reports the rows still outstanding per rule, so each
     slice shows its rows going to zero; it must report zero overall before the release.
  2. The tour programs (`sdks/conformance/tour/`, one per language, taken from `simple-api-tour.md`) must compile and run
     against local stand-ins and all six must print the same output.
- **No old and new names side by side.** Each slice replaces; there are no shims (owner rule).

## 3. Phases

### Phase 0: acceptance harness

| Step | Work | Done when |
|---|---|---|
| 0.1 | Create `release/0.2.0` from `main`. Record the 0.1.8 baseline: API locks, conformance results, `verify_siblings.py` result. | Baseline artefacts stored under `sdks/conformance/baseline-0.1.8/`. |
| 0.2 | Add `check_design_surface.py` (parses the before/after tables, compares with `sdks/generator/api/python.txt`) in report mode, grouped by rule. | It runs in CI and prints the outstanding rows per rule. |
| 0.3 | Extract the six tour programs into `sdks/conformance/tour/`, with a runner per language and local stand-ins for everything external: the scripted chat-completions model that `check_readme_quickstarts.py` serves; the existing stdio MCP fixture (`sdks/conformance/fixtures/mcp_stdio_server.py`) in place of `npx -y mcp-server-time`; a local HTTP server for `Web.fetch_page`, `RemoteAgent` and the A2A endpoint; port 0 for `HttpServer` and `ControlPlaneServer`; a temporary directory for every path. The runner applies these at extraction time, with no test hook in the SDKs: it puts an `npx` shim first on `PATH` that starts the stdio MCP fixture (a POSIX script and an `npx.cmd` for the Windows runners), rewrites the two URL literals (`https://example.com`, `https://agents.example.com/a2a`) to the local server, and runs each program in its temporary directory. The substitution table is part of the runner, so the tour document itself stays as written. | The runners exist, in report mode (expected to fail until phase 2). |

### Phase 1: vertical slices

Each slice is one pull request and lists what it changes in Rust (R), the description (D) and the
emitters (E); every slice also updates cases, tests, locks and quick starts as section 2 says. The order is the order
of dependency: a later slice uses what an earlier one introduced.

| Slice | Rules and design | R | D | E |
|---|---|---|---|---|
| S1 No client | Rule 1, D1 | Delete `ish_ffi_client_open`, `ish_ffi_client_close`, `ish_ffi_client_require_open` and `clients()`; ABI `0x0005_0000`; `client_closed` leaves the public error list | Constructors and entry points lose the client; `ClientOptions` goes. `IshClient` stays for now as a plain object with no options, `open` or `close`, because it is still the only path to `agent.run` and to the operations without a class; it is emptied by S7, S8 and S10 and deleted in S10 | Native loaders load the library on first use (`ISH_NATIVE_LIBRARY` or the packaged default) |
| S2 Namespaces | Rule 15 | — | The top-level, `types` and `errors` split for the symbols that exist at this point; later slices add their names to it, converging on the 53 top-level names by S10 | Module layout and export lists in all six |
| S3 Values and constructors | Rules 2, 4 (constructors), 17, 19; 6.10 | `x-ish-handle` on handle members | The value pattern for the existing facades and `AguiEvent` (no handle); the existing stateless classes become static (`SecurityClient`, `CodeEvaluator`, `EvaluationClient`, `DecisionsClient`, `WebTools`, renamed in S8); `attach`/`borrow` removed. `Tool` and `Subagent` come in S6, `Agent` in S7, `Model` and the static `Trace` in S8 | Every class a value until first use (lazy handle), `close` releases it; required constructor members positional in five languages, struct members in Go |
| S4 Call shapes | Rules 4, 14, 16, 20, 23; 6.8, 6.11, 6.12 | Required members from the audit and the reviews (`simple-api-required-audit.md`: 59 REQUIRE, 6 EITHER-OF; `sandbox.write_file` `content`, `events.publish`, `events.subscribe`, `fleet.launch` `prompt`, `workflow_id`); `required_order` on every operation; the three silent denials become `invalid_argument`; `x-ish-host` on `cancellation` and on every optional function | Positional required members, then required functions or tools, then named options | Python `**options: Unpack[...]` and keyword-only host options, which needs the Python request and data types generated as `TypedDict`s (PEP 692), so that part of rule 25 lands here for Python; TypeScript trailing object, C# named optional parameters, Go/Java/Rust request literals; `Run`/`RunWith` short forms in Go and Rust |
| S5 Bare results | Rule 5 | — | Single-member responses unwrapped | Return types in all six |
| S6 Functions and tools | Rules 6, 12, 13; D2, D3, D11, D12 | Tool parameter short form parsed wherever a tool descriptor enters Rust (`agent.run`, `agent.stream.open`, `tool.from_descriptors`), unknown types refused; `x-ish-type: json_object` on tool arguments; full JSON Schema in `schema` | `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent` replace `ToolHandler` and the subagent handler; the other handler types stay public until their callers take plain functions (agent callbacks in S7; graph nodes, MCP server and data-policy engines in S8) and become internal in S10 | Plain functions everywhere `(arguments, cancellation)`; `is_async`; tool arguments typed as each language's JSON object type; Rust tool functions take `Cancellation` by value and return any `Serialize` value |
| S7 The agent | Rules 2, 7, 10, 18; D7, D9, D14; 6.9–6.11 | Agent definition struct flattened into `AgentRunRequest`; aliases removed (`agent_name` → `name`, `system_prompt` → `instructions`); `model` string and `model_config` (refused together); `skill_paths`; handle members `context`, `skills`, `memory`, `sandbox`, `plan`, `event_bus`, `persistence`, `data_policy`, `secret_masker`, `object_table`, `blob_table`; `mcp_servers`, `mcp_clients`, `web`; callback members `on_event`, `on_lifecycle`, `on_tool_stage`, `policy_handler`, `model_handler` and `async_model_handler` (refused together), `draft_model_handler`, `persistence_hooks`; objects join the agent instead of `agent_tools()`; `agent.stream` result fails with `stream_not_finished` before the end | `Agent.run`, `run_async`, `stream`, `stream_async`, `validate`, and the `workflows` member; the request API (`IshClient.agent_run`, `AgentHandlers`, `HostTool`, …) leaves `IshClient` and becomes internal | `AgentStream` iterable in all six (TypeScript `Iterable<StreamEvent>` on `agent.stream.advance`/`agent.stream.event`); `result()` non-optional |
| S8 Names and merges | Rules 3, 8, 11, 24; D10; 6.9–6.13 | One mailbox handle kind with optional `path`; MCP tool set folded into the client; `a2a.send` builds, records and routes; `cycle_detector.record` hashes the payload; `data.blob.clear` deletes files; `sandbox.execute` takes per-call limits; `side_effect` derives `idempotency_key`; graph run (`ish_ffi_workflow_graph_run`) and `workflow.graph.validate` take the graph handle, `graph` refused with the handle; eval run handle kind for `EvalRun`; `permissions.check_file_tool` returns the decision; wire member renames (`from`/`to` → `source`/`target`, `input` → `text`, `module_b64` → `module`, `bytes` → `data`) | Class renames (`Context`, `Memory`, `Skills`, `Workflow`, `Graph`, `OtelExporter`, `Web`, …), merges (`Mailbox`, `McpClient`), `EvalRun`; method renames and moves (one place per operation, including the `IshClient` operations that move to a class or to a new home such as `Fleet.launch`, `HttpServer`, `Trace.parse`, `McpClient.call`, `Model.generate`); plain functions for the remaining callers (`Graph.add_node(name, function)`, `McpServer.serve_stdio(tools)`, the optional `engine` function of `DataPolicy` and `SecretMasker`); removals (`handle_id`, `opened`, `with_engine`, `agent_tools`, `validate_graph`, `build`); `check_facades.py` rejects builtins and keywords as parameter names | Spelling per language |
| S9 Plain values and literals | Rules 13, 18, 21, 25, 26, 27 | `bytes` schema kind (base64 on the wire) replacing integer lists and `_b64` strings | Enum members accept their strings where the language allows; `error.details` replaces `typed_details()` | Go zero values, `new(x)` and `errors.AsType` (Go 1.26 in `go.mod`, CI pinned with `actions/setup-go`); Rust plain fields (non-`Option` strings, `Vec<T>`, and zero- or false-default scalars, serialised with `skip_serializing_if`) and chained setters taking `impl Into<T>`; enum strings (Python `Literal`, TypeScript unions, Go untyped constants, C# implicit conversion); nested data as literals (TypeScript object literals, C# target-typed `new()`, Go composite literals with elided element types); the `bytes` kind as each language's byte type; `error.details` in all six |
| S10 Internal tier | Rule 9, D8 | `internal: true` on every operation the before/after list calls internal | Internal facades and methods; `IshClient`, by now holding no public operation, is deleted; the remaining handler types (`ModelHandler`, `StreamHandler`, `LifecycleHandler`, policy and storage handlers) | Not emitted publicly; kernels and conformance runners still reach them |

### Phase 2: acceptance

| Step | Work | Done when |
|---|---|---|
| 2.1 | Add one conformance case per new behaviour: the thirteen in section 8 of the proposal, plus `required_member_missing_is_invalid_argument`, `data_policy_check_requires_target_tool`, `mailbox_path_makes_it_durable`, `side_effect_derives_idempotency_key`, `workflow_run_graph_takes_graph`, `eval_run_object_records_and_finishes`, `stream_result_before_end_fails`, `bytes_round_trip`, `optional_function_is_named_option`, `value_first_use_error_names_member`. (Cases that a slice's own behaviour needed were already added in that slice.) | `check_conformance_coverage.py`: every case in all six SDKs, every error code asserted. |
| 2.2 | `check_operation_coverage.py --report`; a full run with `ISH_OPERATION_TRACE_DUMP`; `check_wrapper_fault_injection.py` with and without `--mutate`; `check_unit_test_mutation.py`. | No new survivor in `mutation_survivors.json` or `fault_injection_survivors.json`. |
| 2.3 | `check_design_surface.py` switches to failing mode. | Zero rows outstanding. |
| 2.4 | The tour runners switch to failing mode. | All six tour programs compile, run, and print identical output. |

### Phase 3: in-repository documentation

`sdks/README.md`: the new "Tool kinds" row and the edits to "Construction syntax" and "Optional and default parameters";
`ARCHITECTURE.md`; `AGENTS.md` (its operation guide still describes hand-written kernels and the request API); the
conformance guide; a `MIGRATING-0.2.md` generated from the before/after list. README quick starts already moved with
their slices.

### Phase 4: one published crate (rule 22)

`ish-core` depends on the eight runtime crates and on `ish-server`, and `ish-harness` depends on `ish-core`, so the move
cannot be split crate by crate without a dependency cycle or private items crossing crates. Afterwards the dependency
runs the other way: the thin `ish-core` crate that builds the native library depends on `ish-harness`. It is one pull request:

| Step | Work |
|---|---|
| 4.1 | **The move, in one pull request.** The runtime library crates (`ish-caps`, `ish-context`, `ish-data-plane`, `ish-engine`, `ish-eval`, `ish-models`, `ish-storage`, `ish-workflows`) and the `ish-server` library become private modules under `crates/ish-harness/src/runtime/`, keeping their module boundaries, with `pub` items becoming `pub(crate)`; the `ish-server` library code sits behind the `server` feature, as it does in `ish-core` today. The C ABI code moves to `crates/ish-harness/src/ffi/` as a `#[doc(hidden)]` module, always compiled, because the generated Rust SDK calls the C ABI functions directly (today `ish_core::ffi::...`, which the Rust emitter changes to `crate::ffi::...`). **The native library keeps its name.** `crates/ish-core` stays in the workspace as a thin crate with `[lib] name = "ish_core"` and `crate-type = ["cdylib"]`, whose only source re-exports `ish_harness::ffi`; it builds `libish_core.so`, `libish_core.dylib` and `ish_core.dll` exactly as today, so the loaders, `build_wheel.py`, the C# project template, the workflows, `scripts/build-native.mjs` and every `cargo build -p ish-core` stay as they are. A symbol check added in this pull request (the exported symbols of the built library against the entry points in `sdks/c/include/ish.h`) proves every `ish_ffi_` function is still exported. `ish-server` and `ish-cli` become binaries of `ish-harness` behind the `server` and `cli` features (`cargo install ish-harness --features cli`). The generated SDK stays in its own module tree (for example `src/api/`), the only generated, git-ignored part, and the crate's `include` list (today `src/*.rs`) becomes `src/**/*.rs`, so `cargo publish` packages the generated tree despite `.gitignore`, as it does for `src/*.rs` today; `check_generated.py`, `check_wrapper_only.py`, `check_sdk_size_budget.py` and `generate.py` scope their Rust checks to that tree and treat `src/runtime/`, `src/ffi/` and `src/bin/` as Rust core, as `crates/ish-core` is treated today; every script that reads Rust sources or schemas under `crates/ish-core/` (75 references in 29 scripts today, among them the C ABI scanner of `generate.py`, `describe/build.py`, `check_abi_manifest.py`, `check_facades.py` and `sync_data_plane_schemas.py`) reads them from `crates/ish-harness/` instead, and `git grep 'crates/ish-core/'` must find only the thin crate's own files; `rust_public_api_inventory.py` excludes the hidden `ffi` module. **No crate is deleted or renamed; the other twelve are deprecated and no longer used.** The ten folded crates (`ish-caps`, `ish-context`, `ish-data-plane`, `ish-engine`, `ish-eval`, `ish-models`, `ish-storage`, `ish-workflows`, `ish-server`, `ish-cli`) and `ish-testkit` keep their names and their directories: each directory becomes a deprecation stub (its `Cargo.toml` with the same name, `description` and README saying it is deprecated and replaced by `ish-harness`, `[badges] maintenance = { status = "deprecated" }`, and a `lib.rs` (or, for `ish-cli`, a `main.rs`) holding only that notice), stays a workspace member so it keeps building, and is never a dependency of `ish-harness` again. `ish-testkit`'s 31 lines of mock model and mock tool helpers, used in the workspace only by `ish-core`'s re-export (`pub use ish_testkit as testkit`, which goes) and its own tests and example, are copied into `ish-harness` as a `#[cfg(test)]` module; its tests, and its `mock_demo` example rewritten as a test, move with them. The thin `ish-core` crate keeps its name too, so it is a thirteenth crate in the same position: it is published once more with its deprecation notice like the others. In the same pull request, `publish_crates.py` and `check_rust_packages.py` publish and check `ish-harness`, plus the twelve deprecation stubs for the 0.2.0 release only (a list in the script, so no `Cargo.toml` changes after the release), and the workspace `cargo test` and `cargo clippy` commands (CI and `AGENTS.md`) add `--all-features` so the server and CLI code is still built, tested and linted; CI is green when it lands. |

Done when `cargo publish --dry-run -p ish-harness` succeeds with no dependency on any of the twelve deprecated crates, each deprecated crate builds as its stub, every gate passes,
and `rust-public-api-surface.json` lists only the generated public API. This phase touches crate layout, not the
surface, so it can run beside phase 1 as long as each of its pull requests rebases on the slices already merged; it must
land before the release.

### Phase 5: sibling repositories

| Repository | Work | Size |
|---|---|---|
| `ish-examples` | Every example moves to the new surface; the six languages keep producing identical output. | 61 of 65 source files |
| `ish-harness.github.io` | Guides and quick starts rewritten; the API reference regenerates; request-API material removed. | 36 pages |
| `ish-code` | Agent loop moves from `client.agent_run` to `Agent`; facade calls updated. | 3 files |
| `ish-benchmarks` | Adapters move to `Agent` and `Tool`, with byte-identical tool schemas so parity holds. Only after the 0.1.8 runs finish. | 18 files |

The release-candidate commit on `release/0.2.0` already carries version 0.2.0 (phase 6, step 6.1), so the gate tests what ships. Gate: `python3 sdks/conformance/verify_siblings.py --examples ../ish-examples --site ../ish-harness.github.io --code ../ish-code`
prints `RESULT: PASS` against packages built from that commit.

### Phase 6: release

| Step | Work |
|---|---|
| 6.1 | Before phase 5: version 0.2.0 across the workspace and the six packages, the Go module requiring Go 1.26, on `release/0.2.0`. That commit is the release candidate. |
| 6.2 | After phase 5 passes on the release candidate: merge `release/0.2.0` into `main` without further changes, tag that commit, and publish it with `release-all.yml` (crates.io: `ish-harness`, plus one final 0.2.0 release of each of the twelve deprecated crates carrying only its deprecation notice, after which they are not published again; nothing is yanked, so code pinned to 0.1.x keeps building; PyPI, npm, Go module, NuGet, Maven). The baseline from step 0.1 is kept for the release notes. |

## 4. Order and parallelism

```
0 ─► S1 ─► S2 ─► S3 ─► S4 ─► S5 ─► S6 ─► S7 ─► S8 ─► S9 ─► S10 ─► 2 ─► 3 ─► 6.1 ─► 5 ─► 6.2
      └──────────────── 4.1 (crate layout, rebased on merged slices) ─────────┘
```

S1 comes first because every later slice generates constructors without a client; `IshClient` survives S1 only as the path to what has no class yet, and S7, S8 and S10 empty it before S10 deletes it. S3 introduces values and handle
members that S4 (call shapes) and S7 (agent members) rely on. S6 introduces `Tool` before S7 gives the agent its
`tools`. S8 renames last among the shape slices so the earlier slices are reviewed against stable 0.1.8 names. S10 hides
operations only after every public path to them is in place. Phase 5 starts once phase 2 is green, from packages built
from the release candidate (6.1); 6.2 publishes exactly that commit.

## 5. Risks

| Risk | Mitigation |
|---|---|
| The tour or before/after list hides a shape one language cannot generate | Phase 0 makes both executable before S1; a failure is a design defect, fixed in the design documents first, then in code |
| Lazy handle creation (rule 19) moves some errors from construction to first use | `Agent.validate()` checks an agent early; for other values the first-use error names the member (conformance case `value_first_use_error_names_member`) |
| A slice is too large to review | Every slice is one pull request, because CI regenerates all six SDKs from the Rust schemas and a Rust-only half would break them. Large slices (S4, S7, S8) are reviewed commit by commit inside the pull request (Rust, description, each emitter, cases and locks), and only the whole pull request has to be green |
| Go 1.26 not yet on a CI runner image | `actions/setup-go` with `go-version: '1.26'` in S9 |
| Synchronous iteration of `AgentStream` in TypeScript over the native binding | Built on the existing pull operations (`agent.stream.advance`, `agent.stream.event`); covered by the tour and a conformance case |
| The thin `ish-core` cdylib might not export the `ish_ffi_` functions it re-exports from `ish-harness` | The symbol check in 4.1 fails the pull request if any entry point of `ish.h` is missing; the fallback is to generate the `ish-core` source as one forwarding `#[no_mangle] extern "C"` function per entry point from `operations.json`, so nothing is written by hand and the library name still does not change |
| Crate move (phase 4) disturbs build times, features and the generated-code checks | Module boundaries kept; checks scoped in the same pull request as the move; CI time measured before and after |
| Sibling repositories drift during the long branch | Phase 5 starts only after phase 2, from one release-candidate build |
| Benchmark parity | `ish-benchmarks` changes only after the 0.1.8 runs; tool schemas byte-identical (`AGENTS.md` invariant 2) |

## 6. Definition of done

- `check_design_surface.py`: zero outstanding rows; the six tour programs pass with identical output.
- All `AGENTS.md` build and test commands pass, including the conformance, fault-injection and mutation gates.
- `cargo publish --dry-run` succeeds for `ish-harness` alone.
- `verify_siblings.py` prints `RESULT: PASS`.
- 0.2.0 is published in all six package registries, and `main` carries the release.
