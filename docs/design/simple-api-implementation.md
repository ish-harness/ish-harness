# Implementation path: the simple API in 0.2.0

Companion to [the simple API proposal](simple-agent-api.md). It lists everything that changes for 0.2.0. The target
surface is fixed by three documents, which this plan treats as the acceptance specification:

- [simple-agent-api.md](simple-agent-api.md): rules 1–27 and the review record (6.8–6.13);
- [simple-api-before-after.md](simple-api-before-after.md): every public symbol of 0.1.8 and what it becomes;
- [simple-api-tour.md](simple-api-tour.md): one program per language that uses every public symbol.

Nothing here adds to the design. Where implementation found a fact the design did not account for, it is listed in
section 1 with a resolution.

## 1. Findings that shape the plan

| # | Finding | Consequence |
|---|---|---|
| F1 | Operations do not take a client. The kernels call `ish_ffi_client_open` once and `ish_ffi_client_require_open` before each call (`crates/ish-core/src/ffi/c_api.rs`); a client owns no handles. | Removing the client is a kernel change plus deleting three C ABI entry points; the ABI version moves from `0x0004_0000` to `0x0005_0000`. |
| F2 | The SDKs, kernels included, are generated (`HAND_WRITTEN_CAP = 0` in `sdks/generator/check_generated.py`); library loading lives in the emitters (`emit/*_native*.py`, `targets/native_library.py`). | Every SDK change is a generator change. No SDK source is edited by hand. |
| F3 | Generated SDK code is not committed; CI regenerates first. A change in Rust, the description or an emitter changes all six SDKs at once. | The change cannot be split into independently green pieces without temporary in-between surfaces, so it is not split: everything lands together (section 2). |
| F4 | The tour has never been compiled. | The six tour programs become compile-and-run tests and part of the acceptance gate. |

## 2. One change, one release

0.2.0 is one change. There are no phases, no partial releases and no in-between surfaces: 0.1.8 is followed directly by
the complete 0.2.0 surface, and nothing old is kept beside anything new (no shims, owner rule).

- **One branch, one pull request.** All work happens on `release/0.2.0` and reaches `main` in one pull request. Inside
  the branch, commits are grouped by area (section 3) so the change can be reviewed piece by piece, but only the final
  state has to pass the gates (section 4); intermediate commits need not. `main` stays on 0.1.8 until that pull request
  merges, so a 0.1.9 fix remains possible meanwhile.
- **Generated, never hand-written.** Rust owns behaviour; the language-neutral description (`sdks/c/abi/facades.json`,
  `sdks/generator/describe/runtime.json`, `describe/build.py`) and the Rust schemas own shape; the emitters own spelling.
  `glue.json` stays empty and the hand-written cap stays 0.
- **The siblings ship in the same release.** `ish-examples`, `ish-harness.github.io` and `ish-code` are updated on
  their own `release/0.2.0` branches alongside, verified together against packages built from this branch, and merged
  when 0.2.0 is published. `ish-benchmarks` is updated in the same release too, once its 0.1.8 runs have finished; 0.2.0
  is published after that.
- **The crate layout does not change** (rule 22): no crate is merged, moved, renamed or deleted, and the native library
  keeps its name.

## 3. The change, by area

### 3.1 Rust (`crates/ish-core` and the runtime crates)

| Item | Design source |
|---|---|
| **No client.** Delete `ish_ffi_client_open`, `ish_ffi_client_close`, `ish_ffi_client_require_open` and `clients()`; ABI `0x0005_0000`; `client_closed` leaves the public error list. | Rule 1, D1, F1 |
| **Agent definition.** A Rust struct for the agent definition, flattened into `AgentRunRequest` with serde so the two cannot drift; per-run members stay only in `AgentRunRequest`. Aliases removed (`agent_name` → `name`, `system_prompt` → `instructions`). `model` string parsed by `model.provider.resolve`, and `model_config`, refused together. `skill_paths` (catalog built per run, released at the end). Handle members `context`, `skills`, `memory`, `sandbox`, `plan`, `event_bus`, `persistence`, `data_policy`, `secret_masker`, `object_table`, `blob_table`; `mcp_servers` (strings) and `mcp_clients` (handles); `web`; `workflows`. Callback members `on_event`, `on_lifecycle`, `on_tool_stage`, `policy_handler`, `model_handler` and `async_model_handler` (refused together), `draft_model_handler`, `persistence_hooks`. Objects join the agent instead of `agent_tools()`. `agent.stream` result fails with `stream_not_finished` before the end. | Rules 2, 7, 10, 12, 18; D7, D9, D14; 6.9–6.11 |
| **Schema annotations and kinds.** `x-ish-handle` (handle kind of a member); `x-ish-host` (host-side members, never sent: `cancellation`, every optional function); `x-ish-type: json_object` on tool arguments; a `bytes` kind (base64 on the wire) replacing integer lists and `_b64` strings. | Rules 13, 19, 23, 27 |
| **Tool parameter short form.** `"city: string, days: integer?"` parsed wherever a tool descriptor enters Rust (`agent.run`, `agent.stream.open`, `tool.from_descriptors`); unknown types refused with a typed error; full JSON Schema in `schema`. | Rule 13, D12 |
| **Required members.** The audit (`simple-api-required-audit.md`: 59 REQUIRE, 6 EITHER-OF) and the review additions (`sandbox.write_file` `content`, `events.publish` `topic` and `payload`, `events.subscribe` `pattern`, `fleet.launch` `prompt`, `workflow_id`); `required_order` on every operation; the three silent denials (`data_policy.check` ×2, `security.check_domain`) become `invalid_argument`. | Rules 4, 20; 6.8, 6.12 |
| **One class per concept.** One mailbox handle kind with an optional `path`; the MCP tool set folded into the MCP client; `a2a.send` builds, records and routes; `cycle_detector.record` hashes the payload; `data.blob.clear` deletes files (the index-only clear becomes internal); `sandbox.execute` takes the per-call limits. | Rule 24; 6.9 |
| **Derived and passed values.** `side_effect` derives `idempotency_key`; the graph run (`ish_ffi_workflow_graph_run`) and `workflow.graph.validate` take the graph handle and build it, refusing `graph` beside it; ids and timestamps filled by Rust where the design says so; the eval run handle kind for `EvalRun`; `permissions.check_file_tool` returns the decision; the callback-step entry point (`ish_ffi_workflow_callback_step_run`) is the one public step runner and `workflow.run_step` is internal. | Rule 18; 6.10–6.12 |
| **Wire member renames.** `from`/`to` → `source`/`target`; `input` → `text` (`model.decide`, `eval.case_id`); `module_b64` → `module`; `bytes` → `data`. | 6.9, 6.13, rule 27 |
| **Internal tier.** `internal: true` on every operation the before/after list calls internal. | Rule 9, D8 |
| Unit tests next to every change. | |

### 3.2 Language-neutral description

| Item | Design source |
|---|---|
| Class names and merges: `Context`, `Memory`, `Skills`, `Workflow`, `Graph`, `OtelExporter`, `Web`, `Security`, `Evaluation`, `Decisions`, … (rule 11, 6.9–6.10); `Mailbox`, `McpClient`, `EvalRun`; internal facades. | Rules 3, 9, 11, 24 |
| Value types `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `AguiEvent` (no handle); static classes `Security`, `CodeEvaluator`, `Evaluation`, `Decisions`, `Web`, `Trace`; every other class a value with a lazy handle; `attach`/`borrow` removed. | Rules 2, 6, 17, 19 |
| Methods: renames and moves (one place per operation, including the former `IshClient` operations' new homes such as `Fleet.launch`, `HttpServer`, `Trace.parse`, `McpClient.call`, `Model.generate`); removals (`handle_id`, `opened`, `with_engine`, `agent_tools`, `validate_graph`, `build`); internal methods. | Rules 8, 9, 11; 6.9–6.12 |
| Removed from the public surface: `IshClient`, `ClientOptions`, the request API (`agent_run`, `AgentHandlers`, `HostTool`, `HostWorkflow`, `HostSubagent`, `ToolDescriptor`) and every handler type (`ToolHandler`, `ModelHandler`, `StreamHandler`, `LifecycleHandler`, policy and storage handlers). Kernels and conformance runners still reach them internally. | Rules 1, 8, 12; D1, D7, D11 |
| Call shape per method: positional required members in `required_order`, then required functions or tools, then named options; plain functions wherever a callback is taken (`Graph.add_node(name, function)`, `McpServer.serve_stdio(tools)`, the optional `engine` of `DataPolicy` and `SecretMasker`, agent callbacks); bare single-member results; short and `With` forms for Go and Rust. | Rules 4, 5, 12, 14, 16, 23 |
| Namespaces: the 53 top-level names; `types` and `errors`. Enum members accept their strings where the language allows; `error.details` replaces `typed_details()`. | Rules 15, 18 |
| `sdks/c/scripts/check_facades.py` enforces the rules: for example no optional function before `cancellation`, no builtin or keyword as a parameter name. | Checklist in 6.7 |

### 3.3 Emitters (all six languages)

| Item | Design source |
|---|---|
| Native loaders load the library on first use (`ISH_NATIVE_LIBRARY` or the packaged default); no client anywhere. | Rule 1 |
| Module layout and export lists: top level, `types`, `errors`. | Rule 15 |
| Values with lazy handles; `close` releases a handle; required constructor members positional in five languages, struct members in Go. | Rules 2, 4, 19 |
| Named options: Python `**options: Unpack[...]` with keyword-only host options, its request and data types generated as `TypedDict`s (PEP 692) with `from __future__ import annotations` and `Unpack` imported from `typing_extensions` only under `TYPE_CHECKING`, so the SDK keeps no runtime dependency and Python 3.11 stays supported; TypeScript trailing object; C# named optional parameters; Go, Java and Rust request literals or setters; `Run`/`RunWith` in Go and Rust. | Rules 14, 16, 23, 25 |
| Bare results. | Rule 5 |
| Plain functions `(arguments, cancellation)`; `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent` with `is_async`; tool arguments typed as each language's JSON object type; Rust tool functions take `Cancellation` by value and return any `Serialize` value. | Rules 6, 12, 13, 26 |
| `AgentStream` iterable in all six (TypeScript `Iterable<StreamEvent>` on `agent.stream.advance` and `agent.stream.event`); `result()` non-optional. | 6.10, 6.11 |
| Plain values: Go zero values, `new(x)` and `errors.AsType` (Go 1.26 in `go.mod`; CI pinned with `actions/setup-go`); Rust plain fields (non-`Option` strings, `Vec<T>`, zero- or false-default scalars with `skip_serializing_if`) and chained setters taking `impl Into<T>`; enum strings (Python `Literal`, TypeScript unions, Go untyped constants, C# implicit conversion); nested data as literals (Python `TypedDict`s, TypeScript object literals, C# target-typed `new()`, Go composite literals with elided element types); the `bytes` kind as each language's byte type; `error.details`. | Rules 13, 18, 21, 25, 26, 27 |

### 3.4 Tests and conformance

| Item |
|---|
| `cases.json` updated for every new shape and member name; one case per new behaviour: the thirteen in section 8 of the proposal, plus `required_member_missing_is_invalid_argument`, `data_policy_check_requires_target_tool`, `mailbox_path_makes_it_durable`, `side_effect_derives_idempotency_key`, `workflow_run_graph_takes_graph`, `eval_run_object_records_and_finishes`, `stream_result_before_end_fails`, `bytes_round_trip`, `optional_function_is_named_option`, `value_first_use_error_names_member`. |
| SDK unit tests, generated tests and the six API locks (`api_lock.py --update`, reviewed against the before/after list). |
| `sdks/conformance/check_design_surface.py` (new): the generated Python API lock must equal the "After" column of `simple-api-before-after.md` sections 5 and 6, row by row. |
| The six tour programs in `sdks/conformance/tour/`, one runner per language, with local stand-ins for everything external: the scripted chat-completions model that `check_readme_quickstarts.py` serves; the stdio MCP fixture (`sdks/conformance/fixtures/mcp_stdio_server.py`) started by an `npx` shim first on `PATH` (a POSIX script and an `npx.cmd` for Windows runners); the two URL literals (`https://example.com`, `https://agents.example.com/a2a`) rewritten to a local HTTP server; port 0 for `HttpServer` and `ControlPlaneServer`; a temporary directory for every path. The substitution table lives in the runner, with no test hook in the SDKs, so the tour document stays as written. |

### 3.5 Documentation in this repository

`sdks/README.md` (the new "Tool kinds" row and the edits to "Construction syntax" and "Optional and default
parameters"); every SDK README quick start; `ARCHITECTURE.md`; `AGENTS.md` (its operation guide still describes
hand-written kernels and the request API); the conformance guide; a `MIGRATING-0.2.md` generated from the before/after
list.

### 3.6 Sibling repositories

| Repository | Work | Size |
|---|---|---|
| `ish-examples` | Every example moves to the new surface; the six languages keep producing identical output. | 61 of 65 source files |
| `ish-harness.github.io` | Guides and quick starts rewritten; the API reference regenerates; request-API material removed. | 36 pages |
| `ish-code` | Agent loop moves from `client.agent_run` to `Agent`; facade calls updated. | 3 files |
| `ish-benchmarks` | Adapters move to `Agent` and `Tool`, with byte-identical tool schemas so parity holds; started only after the 0.1.8 runs finish. | 18 files |

### 3.7 Version

0.2.0 across the workspace and the six packages; the Go module requires Go 1.26.

## 4. Gates

All on the final state of `release/0.2.0`, before its pull request merges:

1. Every `AGENTS.md` build and test command, including the full conformance run, `check_operation_coverage.py`,
   `check_wrapper_fault_injection.py` with and without `--mutate`, and `check_unit_test_mutation.py`, with no new
   survivor; and the description and ABI gates `sdks/c/scripts/check_facades.py`, `sdks/c/scripts/check_abi_manifest.py`
   and `sdks/conformance/check_readme_quickstarts.py`.
2. `check_design_surface.py`: zero rows outstanding.
3. The six tour programs compile, run, and print identical output.
4. `cargo publish --dry-run` succeeds for every crate, with the crate layout unchanged.
5. `python3 sdks/conformance/verify_siblings.py --examples ../ish-examples --site ../ish-harness.github.io --code ../ish-code`
   prints `RESULT: PASS` against packages built from that exact commit, with the sibling branches checked out.

Then, once the 0.1.8 runs in `ish-benchmarks` have finished and its adapters are on 0.2.0, the pull request merges into
`main` without further changes, and that commit is tagged and published with
`release-all.yml` (crates.io: all thirteen crates, as today; PyPI, npm, Go module, NuGet, Maven), and the sibling
branches, `ish-benchmarks` included, merge.

## 5. Risks

| Risk | Mitigation |
|---|---|
| The tour or before/after list hides a shape one language cannot generate | The design-surface check and the tour runners are written first on the branch; a failure is a design defect, fixed in the design documents first, then in code |
| One large change is hard to review | Commits grouped by area (Rust, description, each emitter, tests and cases, docs), each reviewable on its own; the design documents are the acceptance specification, so review checks code against them rather than rediscovering intent |
| A long-lived branch drifts from `main` | `main` takes only 0.1.x fixes meanwhile, and each is merged into `release/0.2.0` when it lands |
| Lazy handle creation (rule 19) moves some errors from construction to first use | `Agent.validate()` checks an agent early; for other values the first-use error names the member (`value_first_use_error_names_member`) |
| Go 1.26 not yet on a CI runner image | `actions/setup-go` with `go-version: '1.26'` |
| Synchronous iteration of `AgentStream` in TypeScript over the native binding | Built on the existing pull operations (`agent.stream.advance`, `agent.stream.event`); covered by the tour and a conformance case |
| Benchmark parity | `ish-benchmarks` changes only after the 0.1.8 runs; tool schemas byte-identical (`AGENTS.md` invariant 2) |

## 6. Definition of done

- All five gates of section 4 pass on one commit.
- That commit is `main`, tagged 0.2.0 and published in all six package registries, and the three sibling repositories
  and `ish-benchmarks` are on 0.2.0.
