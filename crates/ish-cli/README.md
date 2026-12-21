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

## Run one headless task

```bash
ish run --model gpt-4o-mini --workspace . --mode readonly \
  --task "Summarize this project"
```

- Set `OPENAI_API_KEY`; use `OPENAI_BASE_URL` for an OpenAI-compatible endpoint.
- The `readonly` default mounts read-only workspace tools.
- `--mode auto` enables file changes and host-shell execution, which is not restricted to the workspace at the operating-system level.

See the [root README](https://github.com/ish-harness/ish-harness#rust-headless-task-runner) for task-file input and the complete safety scope.

## `ish code`: the coding agent and leaderboard runner

`ish code` is the coding agent (the `ish-code` library crate): interactive, or headless for benchmark runners.

```bash
ish code run --task-file task.md --workspace . --model <model> --output-format json
ish code settings --format json --model <model>
ish --version
```

A headless run never prompts, sends nothing but model requests, ends with one JSON result line and exits with status
0 (finished), 2 (bad configuration or usage), 3 (provider failure), 4 (context overflow) or 130 (interrupted). Every
setting has a flag and an `ISH_*` variable (`ISH_MODEL`, `ISH_BASE_URL`, `ISH_API_KEY_ENV`, `ISH_PROVIDER_API`,
`ISH_EFFORT`, `ISH_CONTEXT_WINDOW`, `ISH_MAX_OUTPUT_TOKENS`, `ISH_IMAGES`, `ISH_CONFIG_DIR`, `ISH_TRAJECTORY`,
`ISH_LOG_DIR`). See `crates/ish-code/docs/coding-cli/headless-and-ci.md`.
