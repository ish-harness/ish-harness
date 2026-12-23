# ish-cli

`ish-cli` installs the `ish` binary: the Rust headless task runner of the ISH Harness. It runs one task through the Rust agent runtime and is separate from `ish-server` (the Control Plane service) and from the `ish-harness` SDK crate.

## Install

```bash
cargo install ish-cli
```

From a source checkout:

```bash
cargo install --path crates/ish-cli
```

Each GitHub release also carries the binary for Linux, macOS and Windows; see the
[install instructions](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-code#released-binaries).

## Run one headless task

```bash
ish run --model gpt-4o-mini --workspace . --mode readonly \
  --task "Summarize this project"
```

- Set `OPENAI_API_KEY` or `AZURE_AI_KEY`; use `OPENAI_BASE_URL` or `AZURE_AI_ENDPOINT` for an OpenAI-compatible endpoint
  (with a custom endpoint the key may be left unset). These are the variables every ish model call reads.
- The `readonly` default mounts read-only workspace tools.
- `ish run` exits 0 when the run finished, 1 when it failed and 2 for a usage error, which includes a missing, empty
  or unreadable task.
- `--mode auto` enables file changes and host-shell execution, which is not restricted to the workspace at the operating-system level.

See the [root README](https://github.com/ish-harness/ish-harness#rust-headless-task-runner) for task-file input and the complete safety scope.

## `ish code`: the coding agent and leaderboard runner

`ish code` is the coding agent (the `ish-code` library crate): interactive, or headless for benchmark runners.

```bash
ish code run --task-file task.md --workspace . --model <model> --output-format json
ish code settings --format json --model <model>
ish --version
```

A headless run never prompts, sends nothing but model requests and ends with one JSON result line. Its exit status:

| Status | Meaning |
| --- | --- |
| 0 | Finished |
| 1 | The run failed for a reason that is not the provider's: a tool, the `--db` store, a budget, a guardrail, the run loop itself |
| 2 | Bad configuration or usage |
| 3 | Provider failure |
| 4 | Context overflow |
| 130 | Interrupted |

Every setting has a flag and an `ISH_*` variable (`ISH_MODEL`, `ISH_BASE_URL`, `ISH_API_KEY_ENV`, `ISH_PROVIDER_API`,
`ISH_EFFORT`, `ISH_CONTEXT_WINDOW`, `ISH_MAX_OUTPUT_TOKENS`, `ISH_IMAGES`, `ISH_CONFIG_DIR`, `ISH_TRAJECTORY`,
`ISH_LOG_DIR`, `ISH_SANDBOX`, `ISH_SANDBOX_IMAGE`). See `crates/ish-code/docs/coding-cli/headless-and-ci.md`.
