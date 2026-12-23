# Changelog

## 0.2.1

Handles are built when they are constructed, with one construction rule per language. Agents gain sessions: `Agent.start_session()`, `Agent.serve_acp()` and `Agent.serve_http()` replace `AcpServer`. The coding agent `ish code` gains a headless `run` command for CI and benchmark runners. Run results, usage and warnings are typed, and run totals include compaction, failed attempts, subagents and background jobs.

### Breaking changes

- Every handle a caller constructs runs its Rust creator in the constructor and raises there. `close()` is idempotent; a call on a closed handle fails with `handle_closed`.
- Construction takes required members positionally, then one options value: `ish.NewType(..., ish.TypeOptions{})` in Go, `Type::new(..., TypeOptions)` in Rust, `new Type(..., TypeOptions)` in Java. Java handles lose their `.with<Member>` setters.
- `storage_directory()` and the other creator-response properties of a handle are methods in all six SDKs.
- `compaction` and `compaction_ceiling` replace seven context-management options. `temperature` has no default. `model.supports_temperature` is removed.
- A cancelled agent run returns a result with `stop_reason` `cancelled` instead of raising `stream_cancelled`.
- `AcpServer` and the `acp.*` operations are removed.
- `ish-server` no longer has `POST /api/chat/stream`. Use the session API under `/api/sessions`. `POST /api/chat` stays; it keeps no history between calls.
- ish-studio's chat does not work with `ish-server` 0.2.1 until Studio is updated, because `/api/chat/stream` was removed; use Studio with 0.2.0.
- The Rust crate `ish-caps` no longer exports `ProcessGroupLauncher`; `bash` runs under the job supervisor unless the caller sets its own launcher.
- `McpClient.call_tool` returns a record (`text`, `parts`) instead of a string.
- Go stream loops are `for event, err := range stream.Events()`; a pull error is yielded once and closes the stream.
- `ChatMessage.content` is a list of content parts; `warnings` is a list of `Warning` (`code`, `message`).

### Sessions and agents

- `ish code --sandbox workspace|workspace_network|off` (`ISH_SANDBOX`): `bash` runs under an OS sandbox on Linux and macOS. On for `ish code`, `serve-acp` and `serve-mcp` with the network off; off for `run` and `eval`. Where there is no sandbox (Windows, Linux before 5.19) a warning says so. The sandbox limits what commands can do by accident or by simple means. It was not tested against deliberate attempts to break out, so do not rely on it alone for untrusted code.
- **The `bash` of a session runs under the OS sandbox** (sessions of all SDKs, of ish-server and of `ish code`): it writes only in the session's folders and the sandbox's root, without network. `sandbox` at start or load, or the config option `sandbox`, changes that: `workspace`, `workspace_network` or `off`. The event `sandbox_state`, `info().sandbox` and `tool_start.confinement` say what is enforced; where nothing is (Windows, Linux before 5.19) they say so and commands run without. An app's own functions, MCP servers and hooks are not confined. Commands outside a session (`Agent.run`) run as before.
- `Sandbox.execute` runs its command as `Sandbox.bash` does: it returns when the command ends, without waiting for processes left in the background, and `close()` ends those, including ones in a session of their own and on Windows. What cannot be ended is named in `close_warnings()`. On macOS a program that makes itself a session of its own and whose parent has ended can outlive the close. On Windows it now needs the job supervisor: where that cannot start, the call fails.
- The `bash` of a `Sandbox` with `kernel_isolation` runs isolated too, background jobs included. File tools never open ish's own folders, also with `isolated`.
- `AgentSession`: prompt, cancel, permission answers, modes, config options, background jobs and a durable event log (`events()`).
- An agent's own functions (tools, workflows, subagents, `model_handler`, `policy_handler`, `on_event`) work in sessions and in `serve_acp` and `serve_http` as they do in a run. Session mode `ask` asks before a function that is not declared read-only, `readonly` leaves it out, and a tool with `requires_approval` is asked for at every call. A session asks only when it is started with `interactive` on; otherwise (the default) it refuses what it would ask for. `persistence_hooks` is refused with `invalid_argument`.
- `Agent.serve_acp()` serves ACP on standard input and output; `Agent.serve_http()` serves the session API over HTTP with Server-Sent Events.
- Each call the model makes has one start and one end event. A call that did not run says why in `refused`: the user, a rule, a hook, the policy handler, the mode, an excluded tool, nobody to ask, an unknown tool or arguments that do not fit.
- A session belongs to the agent that made it: another agent over the same store does not find it by its id.
- A stored session stays until it is deleted (`session/delete` over ACP, `DELETE /api/sessions/{id}` over HTTP). ish deletes none on its own, so the storage grows until then.
- Over ACP a free-text option of an agent, such as `model`, is a select that also takes any other text.
- New agent options: `compaction` (on by default), `compaction_ceiling`, `finish_gate`, `tool_toggles`, `preset`. New `ModelConfig` options: `preserve_thinking`, `headers_timeout`, `idle_timeout`, `images`. New `Sandbox` options: `isolated`, `read_only`, `secret_env_vars`.
- The model's reasoning is sent back on every assistant turn, in the field and shape it came in, on Chat Completions, Responses, Anthropic and Gemini.
- `ModelUsage` types all 11 fields. Run results carry `stop_reason` and `background_jobs`. `StreamEvent.attempt` and the `stream_retry` event count attempts from 1.
- New error codes `job_not_ended` and `chunk_refused`.
- A prompt can carry images. They are scaled once to the model's limits. An image that cannot be decoded fails the request with `invalid_argument` (`details.kind` `invalid_image`, with the part's index and the reason) before any model call; nothing is stored, and the session can take the next prompt.
- Guardrails (`blocked_keywords`, `denied_commands`) check the text of prompts, tool arguments, tool results and replies. They do not inspect images.

### Network and MCP

- `Agent.serve_http` and `HttpServer` refuse requests from browser pages of other sites (403) and bodies that are not JSON (415).
- Model providers and MCP servers over HTTP follow no redirect. Gemini's API key travels in the `x-goog-api-key` header.
- MCP over HTTP is Streamable HTTP; the legacy `sse` transport is refused. An MCP tool whose name is taken is offered under a derived name.
- Stdio MCP servers get an allowlisted environment without ish's provider credentials, plus the spec's own `env`.

### Files, tools and permissions

- The model may set only the parameters a tool declares; any other is refused with a message that lists them. Host settings such as `allow_private_hosts` of `fetch_page` come only from the host.
- `write` and `edit` replace a file in one step, so a crash or a full disk does not leave it half written. They keep its owner, group, mode, ACLs and extended attributes; when a new file cannot carry them, or the folder refuses one, the file is written in place, which is not crash-safe. Set-user and set-group-ID bits are kept only for root. Outside isolated mode, a file with hard links is never written in place: the call fails and the file is unchanged.
- `read` of an image gives the model the image; one over 20 MiB is refused.
- Windows: ending a shell of Git for Windows, MSYS2 or Cygwin that is still starting (a `bash` call that is cancelled or times out, a stdio MCP server that is stopped) could make other shells hang for 15 seconds and fail. ish now ends it only while a second shell keeps their shared state whole; when that shell is not ready within 2.5 seconds, the call or server is ended all the same. For an MCP server this holds when its own program is that shell or another program of the same installation; a shell that the server starts through `cmd`, `npx` or any other program is ended as before. When the process that runs ish exits or is killed, Windows ends its MCP servers at once and no shell is held.

### Server (`ish-server`)

- `ISH_ALLOW_STDIO_MCP` allows stdio MCP servers in session requests and `ISH_ALLOW_PRIVATE_MCP_URLS` allows MCP servers at non-public addresses (both off by default); `ISH_ALLOWED_BASE_URLS` lists the endpoints a request may name with a server-side key.
- `ISH_ALLOW_UNCONFINED` lets the clients of ish-server turn a session's sandbox off or let a command run outside it (off by default: 403, `forbidden`). `ISH_ALLOW_STDIO_MCP` also allows them to change which folders are trusted.
- The admin key needs at least 32 non-whitespace characters.
- Issued keys have a role: a `developer` writes and spends, an `auditor` reads the audit entries and traces of its own tenant. Keys issued in the tenant `default` by 0.2.0 no longer work.
- Requests, connections, reads and `decide` calls have limits (413, 429 and 503), and the control database is in write-ahead-log mode.

### Coding CLI (`ish code`)

- `ish code run` runs one task headless: no prompts, the task passed as written, `--task-file` (or `-` for standard input), and `--output-format json` for a one-line JSON result.
- Every setting has a flag and an `ISH_*` variable. Exit statuses: 0 finished, 2 configuration or usage, 3 provider failure, 4 context overflow, 130 interrupted.
- `ish code settings --format json` prints what a run would do, with a `file:line` source for each entry.
- `--trajectory` writes an ATIF trajectory, atomically after every step. `--log-dir` keeps logs in files. `--isolated` states that the run is inside a container.
- The `ish` binary trusts the system's root certificates beside its built-in ones, and those that `SSL_CERT_FILE` or `SSL_CERT_DIR` names.
- `ish code login` stores the provider's API key in the macOS Keychain or the Windows Credential Manager, on other systems in a file only its owner can read; `ish code logout` removes it. A stored key is used only for the provider and address it was entered for, and a variable wins over it.
- `ish code serve-acp` offers sign-in in a terminal, `auth/status`, `auth/status_update` and `logout`, and a `model` option per session (`--models` or `ISH_MODELS`).
- `--mode ask` is refused by a headless run. Subagents, planning, skills and context tools are off by default.

### SDKs and packaging

- The Go module embeds the native library, one module per platform, and extracts it before loading.
- The bundled Linux libraries use rustls with the system's root certificates instead of OpenSSL.
- The macOS wheel is tagged for what its library needs: macOS 11.0 or later on Apple silicon. Earlier wheels claimed macOS 10.13 and Intel.
- The published `ish-harness` crate contains its unit tests.
- Each GitHub release carries the `ish` binary for Linux (static, x86_64 and aarch64), macOS 11 or newer (Apple silicon and Intel) and Windows (x86_64 and ARM64); `scripts/install_ish.sh` installs it on Linux and macOS after checking its sha256. The macOS and Windows binaries are not signed unless the release notes say so, and the file listing marks the unsigned ones.

### Release and CI

- A release publishes only a commit whose CI run passed conformance: every case in all six SDKs on the four release platforms.
- A version that a registry already holds is compared with the tested files; a difference stops the release.
- The `v<version>` tag and the GitHub release are made only after every registry serves the release.
- The Python suite runs on Linux, macOS and Windows, and CI builds the workspace with the minimum Rust version (1.97).
- Every CI action is pinned to a commit and every container image to a digest.

See [the migration guide](MIGRATING-0.2.1.md) for API mappings.

## 0.2.0

The six SDKs expose a shared, Rust-backed API built from values. There is no client to open. Construct an `Agent` directly and pass required method members positionally. Optional members travel together as options, using keyword arguments in Python.

### Breaking changes

- Client and handler wrappers are removed. Supply functions through tools, subagents and other values.
- Use `subagent_definitions` for declarative subagents and `subagents` for host subagents.
- Request and response types live in the SDKs' types namespaces. Errors have typed classes and details.
- Run and stream options carry `approved_actions`, `history`, `trace_id`, `trace_context`, `checkpoint_run_id` and `resume_checkpoint` to Rust.
- `Graph.add_node` returns the node index. `McpServer` registers tools passed to `handle` or `serve_stdio`.
- Unknown skill reads return `{"content": null}`. Tool names beginning with `__ish_` are reserved and refused.
- `ProviderKind` is an open value. Rust validates provider support.

Typed errors take a message and, for errors with details, a details record. The root error takes message, code, details and cause.

See [the migration guide](MIGRATING-0.2.md) for API mappings.
