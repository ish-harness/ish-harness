# Agent Guidelines (`AGENTS.md`)

This file is the operational guide for work in the public `ish-harness`
repository.

## Project overview

ISH Harness is a Rust-core agent runtime. Rust owns portable execution,
context and data-plane operations, workflows, persistence, policy controls,
and protocol state. Rust, Python, TypeScript, Go, C#, and Java expose those
facilities through native APIs and bindings. See [ARCHITECTURE.md](ARCHITECTURE.md)
and [the conformance guide](sdks/conformance/README.md).

## Invariants

1. **Repository scope:** Work only in this repository unless the task names
   another repository. Documentation and examples are maintained at
   <https://ish-harness.github.io/> and
   <https://github.com/ish-harness/ish-examples>.
2. **Benchmark parity:** Comparative evaluations must use identical models,
   inference settings, prompts, tools, sandboxes, and scoring. Never handicap
   an external baseline or give ISH an undocumented advantage.
3. **Tests:** Run relevant Rust and SDK tests after implementation changes.
   Python SDK tests are in `sdks/python/tests/`.
4. **Documentation integrity:** Keep public API documentation aligned with
   Rust and the six SDKs. Avoid unpublished implementation details in public
   docs.

## Build and test commands

Generated SDK code is not committed. After cloning, and after changing Rust operations, the generator or the SDK
description, run `python3 sdks/generator/generate.py` before building or testing anything else (CI does the same as its
first step). It needs only Python 3, `gofmt` and `rustfmt`.

```bash
python3 sdks/generator/generate.py
cargo build --workspace
cargo build --workspace --release
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
uv run --locked --directory sdks/python --extra dev python -m pytest tests -q
python3 sdks/conformance/run.py --sdk all --require-complete --require-surface-complete
python3 sdks/generator/check_generated.py
(cd sdks/go && go vet ./... && go test ./...)
dotnet run --project sdks/csharp/tests/Ish.Harness.Tests.csproj -c Release
mvn -f sdks/java/pom.xml test
```

Benchmark runners and methodology are maintained at
<https://github.com/ish-harness/ish-benchmarks>. Follow that repository's
parity rules and the user's authorized workload and budget.

## Release step: verify the sibling repositories

Before a release is published, the examples, the docs site and `ish-code` must pass against packages built from the release
commit. Check out `ish-examples`, `ish-harness.github.io` and `ish-code` at the commits that will ship with the release (synced to
the new version) and run

```bash
python3 sdks/conformance/verify_siblings.py --examples ../ish-examples --site ../ish-harness.github.io --code ../ish-code
```

It builds local packages of this tree for all six SDKs in private caches, type-checks and runs every example (stdout identical to
Python's) and every docs snippet, builds the site and tests `ish-code`. Publish only when it prints `RESULT: PASS`. See
[the conformance guide](sdks/conformance/README.md#pre-release-gate-for-the-sibling-repositories). It stays out of CI.

## Subsystem map

- `crates/ish-core/`: Rust runtime and C ABI operations.
- `crates/ish-engine/`, `ish-models`, `ish-context`, `ish-data-plane`,
  `ish-storage`, `ish-workflows`, `ish-eval`, and `ish-caps`: shared runtime
  implementations.
- No native binding crates: Python (ctypes: `sdks/python/src/ish/_kernel.py` and the generated `_ish_core.py`) and
  TypeScript (koffi: `sdks/typescript/src/kernel.ts` and the generated `src/generated/native.ts`) bind the C ABI.
- `crates/ish-server/`: optional Control Plane server and SQLite CLI.
- `sdks/`: C ABI, the Python and TypeScript SDKs, the generated Go, C# and Java SDKs
  (`sdks/go`, `sdks/csharp`, `sdks/java`, produced by `sdks/generator`), and the conformance suite.

## Adding or changing a Rust operation

Every operation in `sdks/c/abi/operations.json` must be reachable from all five
host SDKs. When you add one:

1. Implement it in Rust only; SDKs gain no logic. `sdks/c/abi/operations.json` and `sdks/c/include/ish.h` are generated
   from the Rust source by `python3 sdks/generator/generate.py` (a new `extern "C"` entry point or callback alias, its
   `///` doc comment and an ABI version bump all reach the header that way); never edit them by hand.
2. Run `python3 sdks/generator/generate.py` (its output is git-ignored; only `sdks/go/README.md` and the API locks
   `sdks/generator/api/*.txt` are generated files that stay committed). All six SDK public APIs are generated from the one language-neutral
   description `sdks/generator/describe/api.json` (built by `describe/build.py`): the new operation appears as a typed
   method in every SDK with no spec entry and no hand-written code (`check_sdk_ops_generated.py`). Never edit SDK sources by hand except the kernels (`sdks/python/src/ish/_kernel.py`,
   `sdks/typescript/src/kernel.ts`, each Go/C#/Java `kernel/` directory), tests, `cmd`/`conformance` runners and examples;
   `python3 sdks/generator/check_generated.py` fails on drift, a missing generated banner, or an over-budget kernel.
3. Add a conformance case in `sdks/conformance/cases.json`.
4. Run `python3 sdks/conformance/check_operation_coverage.py --report`.
5. After a full conformance run with `ISH_OPERATION_TRACE_DUMP=trace.json`, run
   `python3 sdks/conformance/check_wrapper_fault_injection.py trace.json --limit 40`: Rust fails the
   operation and every SDK that uses it must fail too. Then run it with `--mutate` (Rust returns a poisoned success; the SDK result must change) and
   `check_unit_test_mutation.py --from cases.json` (the same check against each SDK's own unit tests,
   for the pairs the cases did not prove; write `cases.json` with `--mutate --out cases.json`). A new survivor in
   `mutation_survivors.json` fails CI; add or tighten a test instead of listing it. Hand-written SDK code is capped by
   `check_sdk_size_budget.py` (every SDK counted alike: its kernel plus its declared glue as `check_glue.py` counts it,
   under the one hard `HAND_WRITTEN_CAP` of `check_generated.py`; no budget can raise it).
6. The same gates apply to all five SDKs and none has an allowlist of behaviour: `check_sdk_signature_parity.py` (identical
   signatures from the API locks), `check_wrapper_only.py` (one tree-sitter implementation, kernel and generated files
   included; `wrapper_allowlist.json` only lists kernel/native plumbing callables by symbol and category) and
   `check_conformance_coverage.py` (every case in all five SDKs, every error code asserted, identical requests).

Do not add `baseline` entries to `sdks/conformance/operation_exposure.json`. A
new entry needs a real reason, and removing entries as wrappers land is
encouraged.

## Coding conventions

- **Rust:** Use explicit typed errors where practical. FFI exports must use
  `extern "C"` and prevent panics from unwinding across the ABI boundary.
- **Python:** Support Python 3.11+, type public signatures, and follow the
  repository Ruff configuration.
