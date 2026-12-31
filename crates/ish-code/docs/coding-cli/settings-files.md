---
id: settings-files
title: Settings Files, Rules, Trust and Hooks
slug: /coding-cli/settings-files
---

# Settings Files, Rules, Trust and Hooks

The interactive `ish code` and `ish code serve-acp` read two kinds of settings files. A session of an SDK or of the HTTP API reads them when it is
started with `settings_files`; the sessions of `Agent.serve_acp` read them when the server is started with it.

| File | Whose |
| --- | --- |
| `settings.json` in the folder of `sessions.db` (`--config-dir`, else ish's per-user data folder) | yours, for every session |
| `.ish/settings.json` in the session's folder, and in each added folder | the project's |

What a client chose for the session counts first, then what the program was started with (a flag or a variable), then
the project's file, then yours. That holds for the model, the list of models, the effort, the mode, the features and
the sandbox: `--sandbox workspace` confines commands also where a file says `off`, and `--sandbox off` leaves them
unconfined where a file says `workspace`. The interactive session says as it starts which sandbox is in force, whatever
chose it. A value of a file that the session does not take is told as a warning of the session. A file's `model` is offered beside a
list of models of the files, and beside ish's own model where no list was named; a list of models that an application
fixed for the session stays as it is. `ish code run` reads
no settings file: its model, effort and the rest come from flags and variables alone. For rules the strictest wins, wherever it stands: `reject`, then `ask`, then `allow`.

```json
{
  "model": "model-id",
  "models": ["model-id", "other-id"],
  "effort": "high",
  "default_mode": "ask",
  "sandbox": "workspace",
  "planner": true,
  "subagents": false,
  "skills": true,
  "mcp_servers": [
    {"name": "docs", "command": "docs-server", "args": ["--stdio"], "env": [{"name": "DOCS_TOKEN"}]},
    {"name": "web", "url": "https://example.com/mcp",
     "headers": [{"name": "Authorization", "from_env": "WEB_TOKEN", "scheme": "Bearer"}]}
  ],
  "rules": [
    {"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"},
    {"kind": "command_exact", "command": "make deploy", "effect": "reject"},
    {"kind": "edit", "path": "vendor", "effect": "reject"},
    {"kind": "tool", "tool": "fetch_page", "effect": "ask"},
    {"kind": "app_tool", "tool": "deploy", "effect": "ask"},
    {"kind": "server", "server": "docs", "tool": "search", "effect": "allow"}
  ],
  "hooks": [
    {"id": "check-bash", "event": "before_tool", "tools": ["bash"], "command": ["/opt/hooks/check-call", "--strict"],
     "timeout_seconds": 10, "on_failure": "continue"},
    {"event": "turn_end", "command": ["notify-done"]}
  ]
}
```

Every key is optional. A key that is not known is refused, and an error names the place in the file, not the value. A
file holds no secret: name the environment variable that holds it. Only the file of the session's own folder sets a
model, the effort, the mode, a feature or the sandbox; the files of added folders bring rules, hooks and servers. The
time limit of a hook and of an MCP server is `timeout_seconds`. When a session closes, a stdio MCP server has 0.25 s to
exit after its standard input is closed and, on Linux and macOS, 1 s after SIGTERM; then it is killed. So closing takes up
to 1.25 s longer only with a server that ignores both.

`sandbox` is `workspace` or `workspace_network`, and in your own file also `off`, `container` or `container_network`, the
last two with `sandbox_image` for the image. A project's file with one of those is refused as a whole. See
[commands in a container](./sandboxing-and-safety.md#commands-in-a-container).

It can also be one value for each mode, and then changes with the mode of the session:

```json
{"sandbox": {"auto": "workspace", "ask": "workspace_network"}}
```

`plan` and `readonly` have the value of `ask`. A mode that is left out has the value it would have without this file. A
value chosen for the session or with `--sandbox` holds in every mode, and so does a container: name the same one for both
modes, or give it as the one value.

## Rules

A command rule covers a command only when every simple command in it is covered: with `cargo test` allowed,
`cargo test && rm -r x` is asked. What cannot be read for certain (a substitution, a wrapper that runs another command,
an interpreter given its program) is asked too. So is a program ish does not know that is given a command a `reject` or
an `ask` rule names: with `git push` rejected, `some-wrapper git push` is asked. Where nobody can be asked it is refused.
Such a rule can therefore also stop a harmless command, whose words only name the rejected one or a program that runs
others (`mytool env x`).

On Windows no command line is read into rules. A command `allow` rule allows nothing there, so in `ask` mode each command
is asked about and no answer allows it again. `reject` and `ask` rules still hold: a command they name is refused or
asked about, and any other is asked about too.

A `tool` rule is about one of ish's own tools, an `app_tool` rule about a function the application registered. The two
may have one name and are different tools: neither rule says anything about the other. A rule about a function that
was kept for a project by an answer holds for the agent of that name only; agents without a name share theirs, also two
applications that share a store and a folder. No answer keeps a rule for a function named `bash`, `write`, `edit`, `delete`
or `eval_code`: where it is asked, it is asked each time, unless a rule written in a settings file allows it.

A permission request offers such a rule in words, for the session or for the project. The client lists the rules and
removes the ones it kept; a rule of a file is removed in the file. No answer offers to keep a rule for the project when
ish's own data lies in the folder, or when the client is one of a server that does not let its clients change trust;
such a client cannot remove a project's rule either. No answer rejects something for the project: a rejection that is to
last for every session belongs in a settings file.

The change shown in the request for a `write` or an `edit` is made against the file on the disk. Text that an editor
holds and has not saved is not in it.

## Trust

A project's file comes with the repository, so until you trust the folder it can only make a session stricter: its
`reject` and `ask` rules hold, a stricter mode or sandbox and a feature it switches off count, and its servers, `allow`
rules and hooks wait. The client is told with a
`trust_changed` event what the file asks for, and answers with the hash of what it showed. Trust holds for that
content: when the file, or a file in the folder that one of its hooks or servers names, changes, the folder asks again.
Trust is kept with your data, never in the project. To take trust back, decline the folder: that counts at once, in
every session.

What the folder asks for lists the files that trust covers. It does not cover what a command does not name as a word of
its own: the inside of a shell line, a module or script that a tool looks up (`python -m`, `npm run`), a folder, a file
outside the session's folders, and what a program loads by itself. Read those before you trust a folder.

A link or another folder that takes the place of an added folder is not that folder: the session leaves it out, and
says `missing`, until the folder is back.

## Hooks

A hook is a program with its arguments; no shell reads them. It runs at `session_start`, `prompt_submit`,
`before_tool`, `after_tool` or `turn_end`: yours in the session's folder, a project's in the project's folder, which
`ISH_PROJECT_DIR` names (for your own hooks it names the session's folder).

| Key | Meaning |
| --- | --- |
| `event` | when it runs |
| `command` | the program and its arguments, a list |
| `id` | its name in events: 1 to 64 of `a-z`, `0-9`, `_`, `-`, once in the file. Without it, a hash of the hook |
| `tools` | for `before_tool` and `after_tool`: only these tools, by name, or `mcp:<server>/<tool>` for one of an MCP server |
| `timeout_seconds` | its time limit, 30 when left out and at most 600 |
| `on_failure` | for `before_tool` in your own file: `continue` lets the call run when the hook itself fails; `block`, the default, does not |

It gets one JSON object on standard input:

| Member | At |
| --- | --- |
| `event`, `session_id`, `cwd`, `folders`, `mode` | every event |
| `turn_id` | every event of a turn |
| `prompt` | `prompt_submit` |
| `tool`: `id`, `name`, `arguments` | `before_tool`, `after_tool` |
| `result`: `status` (`completed` or `failed`), `text` | `after_tool` |
| `stop_reason` | `turn_end` |

A prompt or a result is cut after 256 KiB. Known secrets in the input are replaced, as they are for a client: provider
keys and the credentials of MCP servers from 8 bytes on, the secrets the agent was given, and what has the form of a key.
One in another encoding (base64, percent-encoded) is not found. The environment of a hook has no provider key and no
declared secret.

[Secret masking](sandboxing-and-safety.md#secret-masking) says what is hidden elsewhere.

A `before_tool` hook that ends with status 2 blocks the call, and what it wrote to standard error (else to standard
output) is what the model is told. A hook that ends with another status, cannot start or takes too long blocks as well,
unless `on_failure` is `continue`. A shell ends with 2 for some errors of its own too, such as a syntax error, and that
blocks whatever `on_failure` says; let a script end with 1 for its own errors (`step || exit 1`). A hook cannot change a
call or allow one. When the application's policy handler changes the arguments of a call, the hook runs again for the
changed ones. The other hooks only report; every run is a `hook_run` event. A hook ends with its process group; a
process that left the group (`setsid`, a daemon) goes on.

### Programs in the workspace

Let the hooks of your own file name programs outside the workspace. Of a program or file inside it, ish compares what
the command names as words of its own: the file is read when the session begins and compared before each start. Once it
changed, came or went (`git pull` is enough), the hook does not start, says so, and before a tool call blocks the call
unless `on_failure` is `continue`. That lasts until the old content is back or a new session begins. What is not
compared is the same as for trust: the inside of a shell line, a module or script a tool looks up, a folder, and what
the program loads.

A hook you add to your file while a session runs takes effect in that session, unless it names a file of the workspace:
such a hook counts from a new session.

Where the sandbox does not keep commands from writing those files, the hook starts from a private copy of the files its
command names. What the script looks for beside itself (`dirname "$0"`, an import) is not there; use `ISH_PROJECT_DIR`.
The report of the run says when it ran from a copy.

## From a client

| | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| List the rules | `session.rules()` | `GET /api/sessions/{id}/rules` | `_ish/session/rules/list` |
| Remove a kept rule | `session.delete_rule(rule_id)` | `DELETE /api/sessions/{id}/rules/{rule_id}` | `_ish/session/rules/remove` |
| See what the folders ask for | `session.trust()` | `GET /api/sessions/{id}/trust` | `_ish/session/trust/get` |
| Answer for a folder | `session.set_trust(path, decision, content_hash)` | `PUT /api/sessions/{id}/trust` | `_ish/session/trust/set` |
| Add a folder | `session.register_folder(path)` | `POST /api/sessions/{id}/folders` | `_ish/session/folders/add` |
| Take a folder away | `session.unregister_folder(path)` | `POST /api/sessions/{id}/folders/remove` | `_ish/session/folders/remove` |

The members of an ACP request are `sessionId` and those of the HTTP body and path. A server started with
`Agent.serve_http` lets its clients change trust only with `allow_stdio_mcp_servers`, and add folders only with
`allow_session_cwd`; otherwise the answer is `forbidden` (403).
