# ISH Code (`ish code`)

ISH Code is the Rust coding-agent CLI (the `ish-code` crate, run as `ish code`) for **ISH (Isolated State
Harness)**. It uses the general agent runtime from the
[`ish-harness` repository](https://github.com/ish-harness/ish-harness), while keeping
workspace discovery, coding tools, terminal approvals, and IDE stdio entry
points out of the six general-purpose SDKs.

For CLI installation and usage documentation, see the [ISH Code guide](https://ish-harness.github.io/docs/ish-code).

## Install

Install the `ish` binary, which includes `ish code`, with Cargo (Rust 1.97 or newer):

```sh
cargo install ish-cli
ish code --help
```

### Released binaries

Each `ish-harness` GitHub release also carries the `ish` binary, so no Rust toolchain is needed. Every archive has a
`.sha256` file beside it. `<arch>` is `x86_64` (also for Intel Macs) or `aarch64` (also for Apple silicon and Windows ARM64).

| System | Archive |
| --- | --- |
| Linux x86_64, aarch64 (static) | `ish-<version>-<arch>-unknown-linux-musl.tar.gz` |
| macOS 11 or newer, Apple silicon and Intel | `ish-<version>-<arch>-apple-darwin.tar.gz` |
| Windows x86_64, ARM64 | `ish-<version>-<arch>-pc-windows-msvc.zip` |

**Linux and macOS.** `scripts/install_ish.sh` in the repository downloads the archive for the machine, checks its sha256
and only then installs `ish` to `~/.local/bin` (`ISH_INSTALL_DIR` changes the folder):

```sh
curl -fsSL https://raw.githubusercontent.com/ish-harness/ish-harness/main/scripts/install_ish.sh | ISH_VERSION=<version> sh
```

If the shell then does not find `ish`, add that folder to your `PATH`; macOS does not have `~/.local/bin` on it by default.

**Windows.** Download the `.zip` and its `.sha256` from the release page, then in PowerShell, in the folder that holds both
(on ARM64 write `aarch64` for `x86_64`):

```powershell
$zip = "ish-<version>-x86_64-pc-windows-msvc.zip"
if ((Get-FileHash $zip -Algorithm SHA256).Hash -eq (-split (Get-Content "$zip.sha256"))[0]) {
  Expand-Archive $zip -DestinationPath "$env:LOCALAPPDATA\Programs\ish"
} else { throw "checksum mismatch" }
```

Add the folder that holds `ish.exe` (`%LOCALAPPDATA%\Programs\ish\ish-<version>-x86_64-pc-windows-msvc`) to your `PATH`.
The binary needs no Visual C++ redistributable. The `bash` tool needs Git for Windows.

**Signing.** The macOS and Windows binaries are **not signed** with a Developer ID or Authenticode certificate, and the macOS
ones are not notarized, unless the notes of a release say otherwise; its file listing marks each unsigned archive "not signed".
The macOS binaries carry an ad-hoc signature, which lets them start but names no publisher. For an unsigned binary:

- macOS marks a file downloaded with a browser and refuses to open it ("Apple could not verify" or "cannot be opened").
  After checking the sha256, remove the mark with `xattr -d com.apple.quarantine ./ish`, or allow it under System Settings,
  Privacy & Security. The install script downloads with `curl`, which sets no mark.
- Windows SmartScreen may show "Windows protected your PC"; after checking the sha256, choose **More info**, then
  **Run anyway**.

A notarized macOS binary carries no stapled ticket, so its first start needs a network connection for macOS to confirm it.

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
| `serve-acp` | ACP over stdio (the engine's ACP server: modes, config options, cancel, `session/load`, permission requests in `ask` mode); sessions are stored in `<config dir>/sessions.db` with `--config-dir`, else in `ish/sessions.db` under the platform's per-user data folder |
| `serve-mcp` | MCP stdio server |
| `login` / `logout` | Stores or removes the provider's API key ([Sign in](#sign-in)) |
| `status` | Provider, model and where the API key comes from (never the key) |
| `settings` | Prints the harness settings record of an invocation (`--format json`, the same options as `run`) |

Interactive commands: `/help`, `/status`, `/clear`, `/compact`, `/undo`,
`/model`, `/context`, `/skills`, `/plan`, `/history` and `/exit`.

`/undo` puts the workspace's files back as they were before the latest agent turn. Before each turn (not in
`readonly` mode) the session records the workspace's files as a commit under `refs/ish/undo/`, built with a temporary
index, and copies the index file of the enclosing Git repository into its Git folder. The working tree, the index, the
stash list and file modification times are left as they are.

- Recorded: tracked, changed and untracked files.
- Not recorded: the files Git ignores, the files of a nested repository, and a file over 100 MiB that has to be read,
  which is named in a warning.

A session keeps one checkpoint, the latest prompt's. It is removed when the session ends, and what a killed session
left behind is removed after seven days.

`/undo` writes back every recorded file the turn changed or deleted and puts the index file back as it was
(staged, partly staged and unmerged entries, and files a sparse checkout leaves out). It deletes a file or folder
only when it saw a `write` or `edit` call of the turn create it. Any other path that is new since the checkpoint
(a file a command made or moved, a file Git ignored when the checkpoint was taken) is left in place and listed,
never deleted. A commit the turn made, a branch it changed and a stash it pushed stay; `/undo` says so when `HEAD`
moved.

`/undo` prints what it restored, removed, left in place and could not restore. When something could not be
restored (a folder now stands where a file was, another Git command holds the index lock) the checkpoint is kept:
put that right and run `/undo` again. What it does not cover is listed in
[the interactive session guide](https://github.com/ish-harness/ish-harness/blob/main/crates/ish-code/docs/coding-cli/interactive-repl.md#undo-checkpoints).

Ctrl-C during a turn cancels the turn, stops the command it was waiting for and returns to the prompt; at the prompt
it ends the session. A turn that fails is reported and the session goes on with the conversation as it was.

## Headless `run`

`run` builds the Rust coding agent, mounts its workspace tools and runs the
model/tool loop.

- Pass one inline prompt or `--task-file`; `--task-file -` reads standard input.
- With `--output-format json`, stdout holds one line, the run's JSON result (`answer`, `stop_reason`, `turns`,
  `usage`, `tool_calls`, `background_jobs`, `warnings`, `duration_ms`, `exit_status`, `version`, and `error` when it
  failed; `usage` has `prompt_tokens`, `completion_tokens`, `reasoning_tokens`, `total_tokens`, `cost_usd`,
  `cost_is_estimate` and `cost_estimate_complete`).
- With the default text format the answer streams to stdout and the result goes to `<log dir>/result.json`, or is the
  last line on stderr. `eval` prints one serialized `AgentResult` per case.
- Diagnostics go to stderr. Exit status: 0 finished, 1 the run failed for a reason that is not the provider's (a
  tool, the `--db` store, a budget, a guardrail, the run loop itself), 2 bad configuration or usage, 3 provider
  failure, 4 context overflow, 130 interrupted (a second signal exits at once).

### Every `run` option

After installing, this invocation uses every option `run`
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
`ISH_LOG_DIR`, `ISH_SANDBOX`); the flag wins. See the headless guide in `docs/coding-cli/headless-and-ci.md` for the result line and
exit statuses.

| Option | Default |
| --- | --- |
| `--workspace`, `-w` | current directory |
| `--model` | `ISH_MODEL`, `OPENAI_MODEL`, `AZURE_AI_MODEL`, then `gpt-4o-mini` |
| `--mode` | `auto` |
| `--output-format` | `text` (`json`: stdout holds only the one-line JSON result) |
| `--subagents`, `--planner`, `--skills`, `--context-tools` | off |
| `--max-turns` | none |
| `--model`, `--base-url`, `--api-key-env`, `--provider-api`, `--effort`, `--context-window`, `--max-output-tokens`, `--images`, `--config-dir`, `--trajectory`, `--log-dir`, `--isolated` | see the headless guide |
| `--sandbox` | `workspace` (commands write only there, without network); `off` for `run` and `eval`; or `workspace_network`; or `container`, `container_network`: commands and file tools run in a container of docker or podman that has the workspace. What a command left running ends with its session; on macOS a program that makes itself a session of its own and whose parent has ended can outlive it |
| `--sandbox-image` | the image of that container (default `buildpack-deps:bookworm`) |
| `--db` | none; selects the SQLite persistence file |

### Permission modes

| Mode | Behaviour |
| --- | --- |
| `auto` | Mounts mutation and host-shell tools without a prompt. Use a disposable workspace for untrusted tasks. |
| `ask` | The interactive session shows a preview of every `bash`, `write` and `edit` call (the command and the folder it runs in, or the file's change as the tool will apply it, with control characters shown as escapes) and runs it only after `y`; a call whose preview cannot be built is refused. A headless `run` refuses `ask` with exit status 2 before any request. |
| `readonly` | Does not mount mutation or process tools. |

### Provider settings

- `ISH_MODEL` (or `OPENAI_MODEL` / `AZURE_AI_MODEL`) selects the model.
- `OPENAI_BASE_URL` (or `AZURE_AI_ENDPOINT`) selects an OpenAI-compatible endpoint, including
  Azure-compatible services.
- `OPENAI_API_KEY` or `AZURE_AI_KEY` holds the key (`--api-key-env NAME` names another variable).
- `--models ID[,ID]` (repeatable) or `ISH_MODELS` names more models of the same provider that an ACP
  session can be switched to.

- For HTTPS the `ish` binary trusts its built-in root certificates and the system's. `SSL_CERT_FILE` (a PEM file) or
  `SSL_CERT_DIR` names other ones to trust in place of the system's, such as a company proxy's.

### Sign in

`ish code login` asks for the provider (default: the configured one) and its API key, which is typed without echo, and
stores it; nothing is called. `ish code logout` removes the stored key of the configured provider, and `ish code status`
says which key a run uses and which keys the file holds.

The key is kept in the macOS Keychain or the Windows Credential Manager, elsewhere in `credentials.json` in ish code's
folder (`--config-dir`, else the `ish` folder of your data folder). `ISH_CREDENTIAL_STORE=file` uses the file on every
system. Only you can read it: mode 0600 on Linux and macOS (one that others can read or own is refused), an access list
that names you alone on Windows. A command that runs as your user without a sandbox can read it too. A Keychain or
Credential Manager that is locked or refuses is an error, not a reason to use the file.

A stored key belongs to its provider and the address it was entered for (`--base-url`): with another address it is not
used, and `login` asks for that one's key. The key comes from the flag's variable (`--api-key-env`), else from the
provider's variable, else from the store. The stored key is kept out of the environment of every command and MCP server
ish starts.

### Stored sessions

ish deletes no session on its own: each stays in `sessions.db` until you delete it, and the storage grows until then.
The full MCP tool results stored for it stay as long, in `sessions.db.mcp/`. An ACP client deletes a session with
`session/delete`. To remove all of them, with no `ish` running, delete `sessions.db`, its `sessions.db-*` files and the
folders `sessions.db.open/` and `sessions.db.mcp/`.

### Benchmarking

- Launch one process per task, with the same task, workspace and model
  settings for each arm, and grade the resulting workspace independently.
- Measure process wall time around the whole command.
- The result's `duration_ms` and model-call usage are separate measurements; their
  difference is not pure harness CPU time.
