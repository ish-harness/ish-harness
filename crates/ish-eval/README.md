# ish-eval

Deterministic evaluation, cryptographic artifact diffing, quality gates, and benchmarking for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-eval
```

## Features

- **Artifact Diffing**: Cryptographic SHA-256 verification of tool and output artifacts across runs.
- **Quality Gates**: Multi-metric evaluation gates with strict assertion verification.
- **Aggregate Metrics**: Summary reporting of pass/fail ratios, latency distributions, and token costs.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-eval)
