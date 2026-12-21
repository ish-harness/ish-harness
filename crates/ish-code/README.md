# ISH Code (`ish code`)

ISH Code is the Rust coding-agent CLI (the `ish-code` crate, run as `ish code`) for **ISH (Isolated State
Harness)**. It uses the general agent runtime from the
[`ish-harness` repository](https://github.com/ish-harness/ish-harness), while keeping
workspace discovery, coding tools, terminal approvals, and IDE stdio entry
points out of the six general-purpose SDKs.

For CLI installation and usage documentation, see the [ISH Code guide](https://ish-harness.github.io/docs/ish-code).

## Install

The installer builds the `ish` CLI (which includes `ish code`) from the public
`ish-harness` source repository:

- Runs on macOS or Linux and needs Git and Rust 1.97 or newer.
- Installs to `~/.local/bin` without `sudo` and leaves shell startup files alone.

```sh
curl -fsSL https://raw.githubusercontent.com/ish-harness/ish-harness/main/crates/ish-code/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
ish code --help
```

| Variable | Effect |
| --- | --- |
| `ISH_CODE_INSTALL_DIR` | Install directory (default `~/.local/bin`) |
| `ISH_HARNESS_REF` | `ish-harness` branch or tag to build (default `main`) |

## Build from source

```sh
git clone https://github.com/ish-harness/ish-harness.git
cd ish-harness
cargo build --release -p ish-cli
export OPENAI_API_KEY=...
./target/release/ish code code --workspace . --mode ask
./target/release/ish code run "Summarize this workspace" --workspace . --model gpt-4o-mini --mode readonly
./target/release/ish code run --task-file ./task.md --workspace . --model gpt-4o-mini --mode auto --output-format json
cat ./task.md | ./target/release/ish code run --task-file - --workspace . --model gpt-4o-mini --output-format json
```

## Commands

| Command | Use |
| --- | --- |
| `code` | Interactive workspace session |
| `run` | Headless task run for shells, CI and benchmarks |
| `eval` | Run a JSONL task set |
| `serve-acp` | ACP over stdio (the engine's ACP server: modes, config options, cancel, `session/load`, permission requests in `ask` mode); sessions are stored in `<config dir>/sessions.db` |
| `serve-mcp` | MCP stdio server |

Interactive commands: `/help`, `/status`, `/clear`, `/compact`, `/undo`,
`/model`, `/context`, `/skills`, `/plan`, `/history` and `/exit`. `/undo` uses
Git stash checkpoints: it keeps pre-session work and restores the state from
before the latest agent turn.

## Headless `run`

`run` builds the Rust coding agent, mounts its workspace tools and runs the
model/tool loop.

- Pass one inline prompt or `--task-file`; `--task-file -` reads standard input.
- JSON mode writes the serialized Rust `AgentResult` to stdout.
- Diagnostics go to stderr, and failures exit nonzero.

### Every `run` option

After installing with `install.sh`, this invocation uses every option `run`
accepts. Replace the model and paths for your environment:

```sh
export OPENAI_API_KEY="..."
ish code run \
  --task-file ./task.md \
  --workspace ./workspace \
  --model gpt-4o-mini \
  --mode auto \
  --output-format json \
  --max-turns 100 \
  --db ./ish-run.sqlite
```

Every setting also has an `ISH_*` variable (`ISH_MODEL`, `ISH_BASE_URL`, `ISH_API_KEY_ENV`, `ISH_PROVIDER_API`,
`ISH_EFFORT`, `ISH_CONTEXT_WINDOW`, `ISH_MAX_OUTPUT_TOKENS`, `ISH_IMAGES`, `ISH_CONFIG_DIR`, `ISH_TRAJECTORY`,
`ISH_LOG_DIR`); the flag wins. See the headless guide in `docs/coding-cli/headless-and-ci.md` for the result line and
exit statuses.

| Option | Default |
| --- | --- |
| `--workspace`, `-w` | current directory |
| `--model` | `ISH_MODEL`, `OPENAI_MODEL`, `AZURE_AI_MODEL`, then `gpt-4o-mini` |
| `--mode` | `auto` |
| `--output-format` | `text` (`json` for machine-readable `AgentResult`) |
| `--subagents`, `--planner`, `--skills`, `--context-tools` | off |
| `--max-turns` | none |
| `--model`, `--base-url`, `--api-key-env`, `--provider-api`, `--effort`, `--context-window`, `--max-output-tokens`, `--images`, `--config-dir`, `--trajectory`, `--log-dir`, `--isolated` | see the headless guide |
| `--db` | none; selects the SQLite persistence file |

### Permission modes

| Mode | Behaviour |
| --- | --- |
| `auto` | Mounts mutation and host-shell tools without a prompt. Use a disposable workspace for untrusted tasks. |
| `ask` | Interactive terminals show a preview and must confirm writes, deletes and process runs. Headless runs decline them. |
| `readonly` | Does not mount mutation or process tools. |

### Provider settings

- `ISH_MODEL` (or `OPENAI_MODEL` / `AZURE_AI_MODEL`) selects the model.
- `OPENAI_BASE_URL` selects an OpenAI-compatible endpoint, including
  Azure-compatible services.
- `OPENAI_API_KEY` or `AZURE_AI_API_KEY` holds the key.

### Benchmarking

- Launch one process per task, with the same task, workspace and model
  settings for each arm, and grade the resulting workspace independently.
- Measure process wall time around the whole command.
- `AgentResult` duration and model-call usage are separate measurements; their
  difference is not pure harness CPU time.
