# Contributing to ISH (`ish-harness`)

Thank you for your interest in contributing to **ISH (Isolated State Harness)**!

ISH is an open-source, high-performance runtime for autonomous LLM agent harnesses, featuring an embedded Rust kernel and polyglot SDKs for Python, TypeScript, Rust, Go, C#, and Java.

---

## 1. Code of Conduct

We are committed to providing a welcoming, inclusive, and harassment-free environment for all contributors. Please treat everyone with respect, professionalism, and constructive feedback.

---

## 2. Licensing

All contributions to this repository are provided under the terms of the **Apache License 2.0**. By submitting a pull request, you agree that your work will be licensed under Apache-2.0.

---

## 3. Architecture Rule: Rust Core vs. Thin SDK Wrappers

Because ISH ships SDKs for six languages (Rust, Python, TypeScript, Go, C#, and Java), it is often tempting to implement a parser, formatter, validator, HTTP handler, or protocol helper directly inside a single language SDK (`sdks/*`). **Do not put portable behavior in language SDKs.** Doing so causes cross-SDK behavioral drift, duplicates bugfixes across five runtimes, and expands security and testing surface.

### What Must Live in Rust Core (`crates/*`)

Implement behavior once in Rust (`crates/*`), expose it via the shared ABI operations and `crates/ish-core/schemas/operation-schemas.json`, and bind to it thinly from each SDK:

- **Execution state machines:** Agent loop, tool dispatch, retries, circuit breakers, durable workflow replay/backoff, transactional side-effect state, async job state, checkpoints, and approvals.
- **Validation, defaults, normalization, and policy:** Model/provider option and environment-variable resolution, permissions, data-plane sanitization, secret masking, `run_id` validation, and server bind/request policy checks.
- **Wire, storage, and protocol contracts:** HTTP status/header/body/error plans, SSE and NDJSON framing, MCP/ACP/A2A/AG-UI dispatch and JSON-RPC/event envelopes, OTLP span projection and export, SQLite WAL schemas/queries, evaluation `.jsonl` parsing, artifact replay, and scoreboard formatting.

### What Belongs in Language SDKs (`sdks/*`) — Host-Boundary Glue Only

Keep `sdks/*` strictly limited to runtime bridging and idiomatic language ergonomics:

- **Host callback scheduling and async primitives:** `asyncio` / `ContextVar`, V8 `Promise` / `AsyncIterable`, .NET `Task` / `IAsyncEnumerable`, Java `CompletionStage`, and Go goroutines.
- **Native cancellation:** `AbortSignal`, `CancellationToken`, `context.Context`, and `asyncio.CancelledError` bridged to Rust cancellation tokens.
- **Native transport/listener integration:** Node `http.Server`, ASP.NET Core Kestrel, Go `net/http`, JDK `HttpServer`, and Python `asyncio` streams that delegate policy, routing, response plans, and stream framing to Rust.
- **Non-serializable host state and idiomatic APIs:** In-process object references (`ObjectTable`, opaque host objects in `ContextStore`) plus language-native types, fluent builders, schema reflection, and exception hierarchy mappings.

### PR Litmus Test

> *"Could two SDKs ever need to make the same decision, validate the same input, or produce the same wire or storage output?"*

If the answer is **yes**, implement it in `crates/*` and expose it through the shared ABI, wrap it thinly across the SDKs, describe it in `sdks/generator/describe/runtime.json` or the ABI manifests (every SDK is generated from `describe/api.json`), and add cross-SDK differential coverage in `sdks/conformance/cases.json`. Pull requests that add portable business logic, protocol formatting, or validation to a single SDK instead of Rust core will be asked to move it into `crates/*`.

---

## 4. Development Workflow

### Rust Core (`crates/*`)

1. Install modern stable Rust:
   ```bash
   rustup update stable
   ```
2. Build all crates:
   ```bash
   cargo build --all-targets
   ```
3. Run Rust unit and integration tests:
   ```bash
   cargo test --all-targets
   ```
4. Verify code formatting and linting:
   ```bash
   cargo fmt --check
   cargo clippy --all-targets -- -D warnings
   ```

### Polyglot SDKs (`sdks/*`)

- **Python (`sdks/python`)**:
  - Uses `uv`; reaches Rust only through the C ABI (`ish/_kernel.py` over ctypes, plus the generated
    `ish/_ish_core.py`). Build `cargo build -p ish-core` and set `ISH_NATIVE_LIBRARY` to the built
    `libish_core`, or run `python3 build_wheel.py` for a wheel that bundles it.
  - Run tests:
    ```bash
    cd sdks/python && uv run pytest tests/ -q
    ```
- **TypeScript (`sdks/typescript`)**:
  - Uses Node.js with the shared C ABI (`libish_core` / `ish_core`) through koffi.
  - Run tests:
    ```bash
    cd sdks/typescript && npm test
    ```
- **Generated SDK code is not committed.** Run `python3 sdks/generator/generate.py` once after cloning (it needs only
  Python 3, `gofmt` and `rustfmt`) and again after changing Rust operations, the generator or the SDK description, before
  building or testing any SDK. Every SDK, the C header and the ABI manifest come from it; only `sdks/go/README.md` and
  the API locks `sdks/generator/api/*.txt` are generated files that stay in git.
- **Go, C#, Java**:
  - Generated by `python3 sdks/generator/generate.py` from the Rust-owned specs; only each SDK's small kernel, tests
    and runners are hand-written (see [`sdks/generator/README.md`](sdks/generator/README.md)).
  - Bound via the shared C ABI (`libish_core` / `ish_core` built from `crates/ish-core`).
  - Ensure `ish-core` is built before running SDK test suites.

All six public SDK APIs are generated from `sdks/generator/describe/api.json`; edit the description or the emitters and
regenerate rather than the generated sources.
`python3 sdks/generator/check_generated.py` fails on drift.

### Conformance & Public API Inventories (`sdks/conformance`)

Whenever public APIs, types, or methods are added or modified:
```bash
python3 sdks/conformance/public_api_inventory.py
python3 sdks/conformance/run.py --sdk all --require-surface-complete
```
When public Rust declarations under `crates/*` change, also regenerate rustdoc JSON and update the Rust API inventory:
```bash
RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS='-Z unstable-options --output-format json' cargo doc --workspace --no-deps
python3 sdks/conformance/rust_public_api_inventory.py
```
Ensure all conformance surface snapshots, API mappings, and differential cases pass without drift.

---

## 5. Pull Request Guidelines

1. **Focus**: Keep pull requests focused on a single feature, bugfix, or subsystem improvement.
2. **Rust-First Core**: Verify that portable logic lives in `crates/*` and the shared ABI rather than being implemented ad hoc in one or more `sdks/*`.
3. **Tests**: Every new feature or bugfix must include corresponding unit and conformance tests.
4. **Commit Messages**: Write clear, descriptive commit messages adhering to conventional commit guidelines (`feat: ...`, `fix: ...`, `docs: ...`, `perf: ...`).
5. **Clean Branches**: Rebase against `main` rather than creating unnecessary merge commits.
6. **No Regressions**: Ensure `cargo test`, SDK test suites, and conformance checks pass locally prior to submitting your PR.

---

## 6. Working with AI Agents

If you are using AI coding assistants or autonomous subagents, please refer to [AGENTS.md](./AGENTS.md) for repository invariants, security boundaries, and architectural guidelines.
