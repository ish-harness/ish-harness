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

```bash
cargo build --workspace
cargo build --workspace --release
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
uv run --locked --directory sdks/python --extra all --extra dev python -m pytest tests -q
python3 sdks/conformance/run.py --sdk all --require-complete --require-surface-complete
```

Benchmark runners and methodology are maintained at
<https://github.com/ish-harness/ish-benchmarks>. Follow that repository's
parity rules and the user's authorized workload and budget.

## Subsystem map

- `crates/ish-core/`: Rust runtime and C ABI operations.
- `crates/ish-engine/`, `ish-models`, `ish-context`, `ish-data-plane`,
  `ish-storage`, `ish-workflows`, `ish-eval`, and `ish-caps`: shared runtime
  implementations.
- `crates/ish-py/` and `crates/ish-node/`: Python and Node.js native bindings.
- `crates/ish-server/`: optional Control Plane server and SQLite CLI.
- `sdks/`: C ABI, six language SDKs, and conformance suite.

## Coding conventions

- **Rust:** Use explicit typed errors where practical. FFI exports must use
  `extern "C"` and prevent panics from unwinding across the ABI boundary.
- **Python:** Support Python 3.11+, type public signatures, and follow the
  repository Ruff configuration.
