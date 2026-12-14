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
