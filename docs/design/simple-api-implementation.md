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
| F1 | crates.io accepts a crate only if every dependency is published. `ish-harness` depends on `ish-core`, which depends on ten internal crates (`ish-caps`, `ish-context`, `ish-data-plane`, `ish-engine`, `ish-eval`, `ish-models`, `ish-server`, `ish-storage`, `ish-testkit`, `ish-workflows`). Rule 22 as written (`publish = false` on the twelve others) cannot be published. | Phase 6 makes `ish-harness` the one published crate by moving the runtime into it as private modules (section 3, phase 6). |
| F2 | Operations do not take a client. The kernels call `ish_ffi_client_open` once and `ish_ffi_client_require_open` before each call (`crates/ish-core/src/ffi/c_api.rs`); a client owns no handles. | Removing the client is a kernel change plus deleting three C ABI entry points; the ABI version moves from `0x0004_0000` to `0x0005_0000`. |
| F3 | The SDKs, kernels included, are generated (`HAND_WRITTEN_CAP = 0` in `sdks/generator/check_generated.py`); library loading lives in the emitters (`emit/*_native*.py`, `targets/native_library.py`). | Every SDK change is a generator change. No SDK source is edited by hand. |
| F4 | Generated SDK code is not committed; CI regenerates first. Wire member renames in Rust flow into all six SDKs automatically, but the conformance cases name members and must change in the same commit. | Each step that renames a wire member also updates `sdks/conformance/cases.json`. |
| F5 | The tour has never been compiled. | Phase 0 turns the six tour programs into compile-and-run tests that fail until the surface exists; they become the end-to-end acceptance gate. |

## 2. How the work is organised

- **One integration branch, `release/0.2.0`.** `main` stays the 0.1.8 line, so a 0.1.9 fix remains possible while the
  surface is half-way. Each step below is one pull request into `release/0.2.0`, and every pull request keeps the full
  CI green (`AGENTS.md` commands). `release/0.2.0` merges into `main` once, at the release.
- **Generated, never hand-written.** Rust owns behaviour; `sdks/c/abi/facades.json`, `sdks/generator/describe/runtime.json`
  and the Rust schemas own shape; the emitters own spelling. `glue.json` stays empty and the hand-written cap stays 0.
- **The design documents are the test.** Two checks are added in phase 0 and run on every pull request:
  1. `sdks/conformance/check_design_surface.py`: the generated Python API lock must equal the "After" column of
     `simple-api-before-after.md` sections 5 and 6, row by row. It reports the rows still missing, so progress is
     measurable; it must report zero before the release.
  2. The tour programs (`sdks/conformance/tour/`, one per language, taken from `simple-api-tour.md`) must compile and
     run against the scripted chat-completions model that `check_readme_quickstarts.py` already serves, and all six must print the same output.
- **No partial public states on `main`.** Old and new names never coexist in a release; no shims (owner rule).

## 3. Phases

Each phase lists its steps (one pull request each unless noted), where the work is, and what "done" means.

### Phase 0: acceptance harness

| Step | Work | Done when |
|---|---|---|
| 0.1 | Create `release/0.2.0` from `main`. Record the 0.1.8 baseline: API locks, conformance results, `verify_siblings.py` result. | Baseline artefacts stored under `sdks/conformance/baseline-0.1.8/`. |
| 0.2 | Add `check_design_surface.py` (parses the before/after tables, compares with `sdks/generator/api/python.txt`) in report mode. | It runs in CI and prints the number of rows still to do. |
| 0.3 | Extract the six tour programs into `sdks/conformance/tour/` with a runner per language, using the scripted chat-completions model of `check_readme_quickstarts.py` so answers are deterministic. Expected output recorded once. | The runner exists and fails on missing symbols (expected until phase 4). |

### Phase 1: Rust core

All in `crates/ish-core` and the runtime crates, with unit tests next to each change. Gate for every step:
`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`,
`python3 sdks/generator/generate.py`, `python3 sdks/c/scripts/check_abi_manifest.py`, and the full conformance run.

| Step | Work | Design source |
|---|---|---|
| 1.1 | **No client.** Remove `ish_ffi_client_open`, `ish_ffi_client_close`, `ish_ffi_client_require_open` and the `clients()` table; bump the ABI version to `0x0005_0000`; `client_closed` leaves the public error list. | Rule 1, D1, F2 |
| 1.2 | **Agent definition schema.** A Rust struct for the agent definition, flattened into `AgentRunRequest` with serde so the two cannot drift. Per-run members stay only in `AgentRunRequest`. Alias removal (`agent_name` → `name`; `system_prompt`/`instructions` → `instructions`). | Section 7, rule 2 |
| 1.3 | **Agent members.** `model` (string, parsed by `model.provider.resolve`) and `model_config` (refused together); `skill_paths` (catalog built per run, released at the end); `memory`, `sandbox`, `plan`, `event_bus`, `persistence`, `data_policy`, `secret_masker`, `object_table`, `blob_table` as handle members; `mcp_servers` (strings) and `mcp_clients` (handles); `web`. Objects join the agent directly, replacing `agent_tools()`. | Rules 7, 10, 18; 6.9 |
| 1.4 | **Schema annotations and kinds.** `x-ish-handle` (handle kind of a member), `x-ish-host` (host-side members, never sent, including `cancellation` and every optional function), and a `bytes` schema kind (base64 on the wire) replacing integer lists and `_b64` strings. | Rules 13, 19, 23, 27 |
| 1.5 | **Tool parameter short form.** `"city: string, days: integer?"` parsed wherever a tool descriptor enters Rust (`agent.run`, `agent.stream.open`, `tool.from_descriptors`); unknown types refused with a typed error; full JSON Schema in `schema`. | Rule 13, D12 |
| 1.6 | **Required members.** Apply the audit (`simple-api-required-audit.md`: 59 REQUIRE, 6 EITHER-OF) and the review additions (`sandbox.write_file` `content`, `events.publish` `topic`+`payload`, `events.subscribe` `pattern`, `fleet.launch` `prompt`, `workflow` `workflow_id`). Set `required_order` for every operation. The three silent denials (`data_policy.check` ×2, `security.check_domain`) become `invalid_argument`. | Rules 4, 20; 6.8, 6.12 |
| 1.7 | **Wire member renames.** `from`/`to` → `source`/`target`; `input` → `text` (`model.decide`, `eval.case_id`); `module_b64` → `module`; `bytes` → `data`. | 6.9, 6.13, rule 27 |
| 1.8 | **One class per concept in Rust.** One mailbox handle kind with an optional `path` (durable when set); the MCP tool set folded into the MCP client (`tools`); `a2a.send` builds, records and routes; `cycle_detector.record` takes the payload and hashes it; `data.blob.clear` deletes files (old index-only clear becomes internal); `sandbox.execute` takes the per-call limits of `sandbox.process.execute`. | Rule 24; 6.9 |
| 1.9 | **Derived and passed values.** `side_effect` derives `idempotency_key` from `intent_id` and `step_id`; the graph-run entry point (`ish_ffi_workflow_graph_run`) and `workflow.graph.validate` take the graph handle and build it (no `graph.build()` result passed); `workflow.graph.validate` refuses `graph`; ids and timestamps filled by Rust where the design says so. | Rule 18; 6.10–6.12 |
| 1.10 | **Behaviour fixes from the reviews.** `eval` run handle kind (for `EvalRun`); `agent.stream` result fails with `stream_not_finished` before the end; `permissions.check_file_tool` returns the decision; the callback-step entry point (`ish_ffi_workflow_callback_step_run`) is the one public step runner and `workflow.run_step` is internal. | 6.10, 6.11 |
| 1.11 | **Internal tier.** Mark every operation the before/after list calls internal (`internal: true` in the operation description), so the generator never exposes it. | Rule 9, D8 |

### Phase 2: the language-neutral description

`sdks/c/abi/facades.json`, `sdks/generator/describe/runtime.json`, `sdks/generator/describe/build.py`,
`sdks/c/scripts/check_facades.py`. Every row of the before/after list becomes data here; nothing is special-cased in an
emitter.

| Step | Work | Design source |
|---|---|---|
| 2.1 | Class names and merges: the renames of rule 11 and 6.9–6.10 (`Context`, `Memory`, `Skills`, `Workflow`, `Graph`, `OtelExporter`, `Web`, …), `Mailbox`, `McpClient`, `EvalRun`; internal facades. | Rules 3, 9, 11, 24 |
| 2.2 | Method names, method moves (one place per operation), removals (`attach`, `borrow`, `handle_id`, `opened`, `with_engine`, `agent_tools`, `validate_graph`, `build`) and the internal method list. | Rules 8, 9, 11; 6.9–6.12 |
| 2.3 | Value types: `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `AguiEvent` (no handle); static classes (`Security`, `CodeEvaluator`, `Evaluation`, `Decisions`, `Web`, `Trace`). | Rules 2, 6, 17 |
| 2.4 | Call shape per method: positional required members in `required_order`, then required functions or tools, then named options; bare single-member results; short and `With` forms for Go and Rust. | Rules 4, 5, 14, 16, 23 |
| 2.5 | Namespaces: the 53 top-level names; `types` and `errors`. | Rule 15 |
| 2.6 | `check_facades.py` learns the rules and rejects a description that breaks them (for example an optional function before `cancellation`, or a builtin as a parameter name). | Checklist in 6.7 |

### Phase 3: emitters

`sdks/generator/emit/` for Python, TypeScript, Go, C#, Java and Rust, plus the native loaders. One rule per pull
request, implemented in all six emitters at once with generated tests, in this order (each later rule builds on the
earlier ones):

1. No client: native loaders load the library on first use from `ISH_NATIVE_LIBRARY` or the packaged default.
2. Namespaces (`types`, `errors`) and the top-level export list.
3. Values with lazy handles: every class is a value until first use; `close` releases the handle (rule 19).
4. Call shapes: positional, named options per language (Python `**options: Unpack[...]`, TypeScript trailing object,
   C# named optional parameters, Go/Java/Rust request literal or chained setters), keyword-only host options.
5. Bare results.
6. Functions without wrappers; `Tool`/`AsyncTool`/`Subagent`/`AsyncSubagent` values; `is_async`.
7. Static classes.
8. Plain values: Go zero values and `new(x)` (Go 1.26 in `go.mod`), Rust chained setters, enum strings where the
   language allows them (rule 18), the `bytes` kind as each language's byte type.
9. Short call forms in Go and Rust (`Run`/`RunWith`).
10. Iteration: `AgentStream` is iterable in all six (TypeScript `Iterable<StreamEvent>`).

Gate for every step: `generate.py`, `check_generated.py`, `check_glue.py`, `check_sdk_size_budget.py` (cap 0),
`check_sdk_signature_parity.py`, `check_wrapper_only.py`, the generated typing tests, and every SDK's own test suite.
`api_lock.py --update` is run in each step and its diff is reviewed against the before/after list.

### Phase 4: conformance and acceptance

| Step | Work | Done when |
|---|---|---|
| 4.1 | Update `cases.json` for the new shapes and add one case per new behaviour: the thirteen listed in section 8 of the proposal, plus `required_member_missing_is_invalid_argument`, `data_policy_check_requires_target_tool`, `mailbox_path_makes_it_durable`, `side_effect_derives_idempotency_key`, `workflow_run_graph_takes_graph`, `eval_run_object_records_and_finishes`, `stream_result_before_end_fails`, `bytes_round_trip`, `optional_function_is_named_option`. | `check_conformance_coverage.py`: every case in all six SDKs, every error code asserted. |
| 4.2 | `check_operation_coverage.py --report`; a full run with `ISH_OPERATION_TRACE_DUMP`; `check_wrapper_fault_injection.py` (with and without `--mutate`); `check_unit_test_mutation.py`. | No new survivor in `mutation_survivors.json` or `fault_injection_survivors.json`. |
| 4.3 | `check_design_surface.py` switches from report mode to failing mode. | Zero rows outstanding. |
| 4.4 | The tour runners switch to failing mode. | All six tour programs compile, run, and print identical output. |

### Phase 5: in-repository documentation

`sdks/README.md` (the new "Tool kinds" row and the edits to "Construction syntax" and "Optional and default
parameters"); each SDK README quick start (`check_readme_quickstarts.py`, `check_readme_format.py`); `ARCHITECTURE.md`;
`AGENTS.md` (its operation guide still describes hand-written kernels and the request API); a `MIGRATING-0.2.md`
generated from the before/after list; the conformance guide.

### Phase 6: one published crate (rule 22)

F1 means the twelve internal crates cannot be unpublished while `ish-harness` depends on them. Plan:

| Step | Work |
|---|---|
| 6.1 | Move the runtime library crates (`ish-caps`, `ish-context`, `ish-data-plane`, `ish-engine`, `ish-eval`, `ish-models`, `ish-storage`, `ish-workflows`) into `crates/ish-harness/src/runtime/` as private modules, keeping their module boundaries; `pub` items become `pub(crate)`. |
| 6.2 | Move the C ABI (`ish-core`) into `crates/ish-harness/src/ffi/` behind a `c-abi` feature; `ish-harness` builds `rlib` for Rust users and `cdylib` (with `c-abi`) as the native library the other five SDKs load. The native artefact name stays the same, so the loaders do not change. |
| 6.3 | `ish-server` and `ish-cli` become binaries of `ish-harness` behind the `server` and `cli` features (`cargo install ish-harness --features cli`); `ish-testkit` becomes a `dev-dependency`-only crate with `publish = false`. |
| 6.4 | `publish_crates.py`, `check_rust_packages.py`, `rust_public_api_inventory.py`, the release workflow and the CI build commands (`cargo build -p ish-core`) move to `ish-harness`. |

Done when `cargo publish --dry-run -p ish-harness` succeeds with no other workspace crate published, and
`rust-public-api-surface.json` lists only the generated public API. This phase can run in parallel with phases 2–4
(it touches crate layout, not the surface) but must land before the release.

### Phase 7: sibling repositories

| Repository | Work | Size |
|---|---|---|
| `ish-examples` | Every example moves to the new surface; the six languages keep producing identical output. | 61 of 65 source files |
| `ish-harness.github.io` | Guides and quick starts rewritten; the API reference regenerates; request-API material removed. | 36 pages |
| `ish-code` | Agent loop moves from `client.agent_run` to `Agent`; facade calls updated. | 3 files |
| `ish-benchmarks` | Adapters move to `Agent` and `Tool`, with byte-identical tool schemas so parity holds. Only after the 0.1.8 runs finish. | 18 files |

Gate: `python3 sdks/conformance/verify_siblings.py --examples ../ish-examples --site ../ish-harness.github.io --code ../ish-code`
prints `RESULT: PASS` against packages built from the release commit.

### Phase 8: release

Version 0.2.0 across the workspace and the six packages; Go module requires Go 1.26; `release-all.yml`; merge
`release/0.2.0` into `main`; tag; publish (crates.io: `ish-harness` only; PyPI, npm, Go module, NuGet, Maven). The
baseline from step 0.1 is kept for the release notes.

## 4. Order and parallelism

```
0 ─► 1.1 ─► 1.2 ─► 1.3 ─► 1.4 … 1.11 ─► 2.1 … 2.6 ─► 3.1 … 3.10 ─► 4 ─► 5 ─► 7 ─► 8
                                    └──────────── 6 (crate layout) ─────────────┘
```

Phase 1 steps are ordered so that later ones build on earlier schema work (1.2 before 1.3, 1.4 before 1.6). Phase 6 is
the only phase independent of the surface work. Phase 7 starts once phase 4 is green, from packages built on
`release/0.2.0`.

## 5. Risks

| Risk | Mitigation |
|---|---|
| The tour or before/after list hides a shape that one language cannot generate | Phase 0 makes both executable before phase 1 starts; a failure is a design defect, fixed in the design documents first, then in code |
| Lazy handle creation (rule 19) changes when errors surface | `validate()` on every value; conformance case for first-use errors; error messages name the member |
| Go 1.26 not yet available on a CI runner image | Pin the Go toolchain in CI (`actions/setup-go` with `go-version: '1.26'`) in step 3.8 |
| Synchronous iteration of `AgentStream` in TypeScript over the native binding | Implement on the existing pull operations (`agent.stream.advance`, `agent.stream.event`); covered by the tour and a conformance case |
| Crate move (phase 6) disturbs build times and `cargo` features | Keep module boundaries as they are; measure CI time before and after; land 6.1–6.4 as separate pull requests |
| Sibling repositories drift during the long branch | Phase 7 starts only after phase 4, from one release-candidate build |
| Benchmark parity | `ish-benchmarks` changes only after the 0.1.8 runs; tool schemas byte-identical (`AGENTS.md` invariant 2) |

## 6. Definition of done

- `check_design_surface.py`: zero outstanding rows; the six tour programs pass with identical output.
- All `AGENTS.md` build and test commands pass, including the conformance, fault-injection and mutation gates.
- `cargo publish --dry-run` succeeds for `ish-harness` alone.
- `verify_siblings.py` prints `RESULT: PASS`.
- 0.2.0 is published in all six package registries, and `main` carries the release.
