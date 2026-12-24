# Agent Guidelines (`AGENTS.md`)

This file is the operational guide for work in the public `ish-harness`
repository.

## Project overview

ISH Harness is a Rust-core agent runtime. Rust owns portable execution,
context and data-plane operations, workflows, persistence, policy controls,
and protocol state. Rust, Python, TypeScript, Go, C#, and Java expose those
facilities through one generated API. See [ARCHITECTURE.md](ARCHITECTURE.md)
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
python3 sdks/generator/check_member_optionality.py   # every generated data-type member is rendered as api.json says in all six SDKs
(cd sdks/go && go vet ./... && go test ./...)
dotnet run --project sdks/csharp/tests/Ish.Harness.Tests.csproj -c Release
mvn -f sdks/java/pom.xml test
```

No test uses the data folder of whoever runs it, where ish keeps sessions when no store is given. The test programs of the
SDKs and the conformance runner set a home folder of their own; a Rust test gives a store, or its test program takes
`crates/ish-testkit/own_home.rs` as a module. CI fails when `scripts/own_home.py` finds something there after the tests;
`python3 scripts/own_home.py -- cargo test --workspace` does the same on your machine, and with `--refuse` in front of the
`--` the tests that use the folder fail and name themselves.

Benchmark runners and methodology are maintained at
<https://github.com/ish-harness/ish-benchmarks>. Follow that repository's
parity rules and the user's authorized workload and budget.

## Release step: verify the sibling repositories

Before a release is published, the examples, the docs site and the `ish-code` repository must pass against the
release commit. Check out `ish-examples`, `ish-harness.github.io` and `ish-code` at the commits that will ship with the release (synced to
the new version) and run

```bash
python3 sdks/conformance/verify_siblings.py --examples ../ish-examples --site ../ish-harness.github.io --code ../ish-code
```

It builds local packages of this tree for all six SDKs in private caches, type-checks and runs every example (stdout identical to
Python's) and every docs snippet, builds the site, and checks the links and install text of `ish-code`. Publish only when it prints `RESULT: PASS`. See
[the conformance guide](sdks/conformance/README.md#pre-release-gate-for-the-sibling-repositories). It stays out of CI.

## Subsystem map

- `crates/ish-core/`: Rust runtime and C ABI operations.
- `crates/ish-engine/`, `ish-models`, `ish-context`, `ish-data-plane`,
  `ish-storage`, `ish-workflows`, `ish-eval`, and `ish-caps`: shared runtime
  implementations.
- No native binding crates: every SDK binds the C ABI through code the generator writes (Python ctypes, TypeScript
  koffi, Go cgo, C# P/Invoke, Java FFM; the Rust crate links `ish-core` in process).
- `crates/ish-server/`: optional Control Plane server and SQLite CLI.
- `crates/ish-harness/`: the Rust SDK crate. Its sources are generated like every other SDK.
- `sdks/`: the C ABI, the generator (`sdks/generator`), the six generated SDKs (`sdks/python`, `sdks/typescript`,
  `sdks/go`, `sdks/csharp`, `sdks/java` and `crates/ish-harness`) and the conformance suite.

## Adding or changing a Rust operation

The public surface has no client and no request objects to call: an `Agent`, a `Tool`, a `Sandbox` and every other class
is a value built from its members (`docs/design/simple-agent-api.md`, rules 1-27). Every public class and method of all
six SDKs is generated from the one language-neutral description `sdks/generator/describe/api.json` and the facade
description `sdks/c/abi/facades.json`. Nothing in an SDK is written by hand: `sdks/generator/glue.json` stays empty and
the hand-written cap in `sdks/generator/check_generated.py` is 0, kernels included. When you add or change an operation:

1. Implement it in Rust only; SDKs gain no logic. `sdks/c/abi/operations.json` and `sdks/c/include/ish.h` are generated
   from the Rust source by `python3 sdks/generator/generate.py` (a new `extern "C"` entry point or callback alias, its
   `///` doc comment and an ABI version bump all reach the header that way); never edit them by hand.
2. Say where it belongs on the public surface: a method of a class, a constructor member, or internal. The description
   (`sdks/c/abi/facades.json`, `sdks/generator/describe/*`) and the emitters (`sdks/generator/emit/*`) decide the
   spelling in every language; `describe/build.py` rebuilds `api.json`. A new operation that no class exposes fails
   `check_sdk_ops_generated.py`.
3. Run `python3 sdks/generator/generate.py`. Its output is git-ignored; only `sdks/go/README.md` and the API locks
   `sdks/generator/api/*.txt` stay committed. Never edit generated code: change Rust, the description or the emitters.
   `python3 sdks/generator/check_generated.py` fails on drift, a missing generated banner, or any hand-written code.
   Review the API-lock diff (`api_lock.py --update`) against `docs/design/simple-api-before-after.md`;
   `sdks/conformance/check_design_surface.py` checks the Python lock row by row.
4. Add a conformance case in `sdks/conformance/cases.json` (one per new behaviour).
5. Run `python3 sdks/conformance/check_operation_coverage.py --report`.
6. After a full conformance run with `ISH_OPERATION_TRACE_DUMP=trace.json`, run
   `python3 sdks/conformance/check_wrapper_fault_injection.py trace.json --limit 40`: Rust fails the
   operation and every SDK that uses it must fail too. Then run it with `--mutate` (Rust returns a poisoned success; the SDK result must change) and
   `check_unit_test_mutation.py --from cases.json` (the same check against each SDK's own unit tests,
   for the pairs the cases did not prove; write `cases.json` with `--mutate --out cases.json`). A new survivor in
   `mutation_survivors.json` fails CI; add or tighten a test instead of listing it.
7. The same gates apply to all six SDKs and none has an allowlist of behaviour: `check_sdk_signature_parity.py` (identical
   signatures from the API locks), `check_wrapper_only.py` (one tree-sitter implementation, generated files included),
   `check_conformance_coverage.py` (every case in all six SDKs, every error code asserted, identical requests) and the
   six tour programs in `sdks/conformance/tour/`, which use every public symbol.

A behaviour fix goes into Rust (or the generator), never into one SDK. The only differences between SDKs are the rows of
the host-ergonomics table in `sdks/README.md`. There is no backward compatibility: break the surface instead of adding an
alias or a shim.

Do not add `baseline` entries to `sdks/conformance/operation_exposure.json`. A
new entry needs a real reason, and removing entries as wrappers land is
encouraged.

## Coding conventions

- **Rust:** Use explicit typed errors where practical. FFI exports must use
  `extern "C"` and prevent panics from unwinding across the ABI boundary.
- **Python:** Support Python 3.11+, type public signatures, and follow the
  repository Ruff configuration.
