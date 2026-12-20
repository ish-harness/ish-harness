# ISH Code (`ish-code`)

ISH Code is the standalone Rust coding-agent CLI for **ISH (Isolated State
Harness)**. It uses the general agent runtime from the
[`ish-harness` repository](https://github.com/ish-harness/ish-harness), while keeping
workspace discovery, coding tools, terminal approvals, and IDE stdio entry
points out of the six general-purpose SDKs.

For CLI installation and usage documentation, see the [ISH Code guide](https://ish-harness.github.io/docs/ish-code).

## Install

The installer builds the CLI from the public `ish-code` and `ish-harness`
source repositories:

- Runs on macOS or Linux and needs Git and Rust 1.97 or newer.
- Installs to `~/.local/bin` without `sudo` and leaves shell startup files alone.

```sh
curl -fsSL https://raw.githubusercontent.com/ish-harness/ish-code/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
ish-code --help
```

| Variable | Effect |
| --- | --- |
| `ISH_CODE_INSTALL_DIR` | Install directory (default `~/.local/bin`) |
| `ISH_CODE_REF` | `ish-code` branch or tag to build (default `main`) |
| `ISH_HARNESS_REF` | `ish-harness` branch or tag to build (default `main`) |

## Build from source

`ish-code` uses path dependencies into `ish-harness`, so clone both
repositories side by side:

```sh
git clone https://github.com/ish-harness/ish-harness.git
git clone https://github.com/ish-harness/ish-code.git
cd ish-code
cargo build --release --locked
export OPENAI_API_KEY=...
./target/release/ish-code code --workspace . --mode ask
./target/release/ish-code run "Summarize this workspace" --workspace . --model gpt-4o-mini --mode readonly
./target/release/ish-code run --task-file ./task.md --workspace . --model gpt-4o-mini --mode auto --output-format json
cat ./task.md | ./target/release/ish-code run --task-file - --workspace . --model gpt-4o-mini --output-format json
```

## Commands

| Command | Use |
| --- | --- |
| `code` | Interactive workspace session |
| `run` | Headless task run for shells, CI and benchmarks |
| `eval` | Run a JSONL task set |
| `serve-acp` | ACP JSON-RPC over stdio |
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
ish-code run \
  --task-file ./task.md \
  --workspace ./workspace \
  --model gpt-4o-mini \
  --mode auto \
  --output-format json \
  --subagents \
  --planner \
  --max-turns 25 \
  --db ./ish-run.sqlite
```

| Option | Default |
| --- | --- |
| `--workspace`, `-w` | current directory |
| `--model` | `ISH_MODEL`, `OPENAI_MODEL`, `AZURE_AI_MODEL`, then `gpt-4o-mini` |
| `--mode` | `auto` |
| `--output-format` | `text` (`json` for machine-readable `AgentResult`) |
| `--subagents` / `--no-subagents` | on |
| `--planner` / `--no-planner` | on |
| `--max-turns` | `25` |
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
