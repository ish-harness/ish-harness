---
id: settings-files
title: Settings Files, Rules, Trust and Hooks
slug: /coding-cli/settings-files
---

# Settings Files, Rules, Trust and Hooks

`ish code serve-acp` reads two kinds of settings files. A session of an SDK or of the HTTP API reads them when it is
started with `settings_files`.

| File | Whose |
| --- | --- |
| `settings.json` in the folder of `sessions.db` (`--config-dir`, else ish's per-user data folder) | yours, for every session |
| `.ish/settings.json` in the session's folder, and in each added folder | the project's |

What a client chose for the session counts first, then what the program was started with (a flag or a variable), then
the project's file, then yours. For rules the strictest wins, wherever it stands: `reject`, then `ask`, then `allow`.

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
  "permissions": [
    {"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"},
    {"kind": "command_exact", "command": "make deploy", "effect": "reject"},
    {"kind": "edit", "path": "vendor", "effect": "reject"},
    {"kind": "tool", "tool": "fetch_page", "effect": "ask"},
    {"kind": "server", "server": "docs", "tool": "search", "effect": "allow"}
  ],
  "hooks": {
    "before_tool": [{"command": ["check-call", "--strict"], "tools": ["bash"], "timeout": 10}]
  }
}
```

Every key is optional. A key that is not known is refused, and an error names the place in the file, not the value. A
file holds no secret: name the environment variable that holds it. Only the file of the session's own folder sets a
model, the effort, the mode, a feature or the sandbox; the files of added folders bring rules, hooks and servers.

## Rules

A command rule covers a command only when every simple command in it is covered: with `cargo test` allowed,
`cargo test && rm -r x` is asked. What cannot be read for certain (a substitution, a wrapper that runs another command,
an interpreter given its program) is asked too. A permission request offers such a rule in words, for the session or, when a settings folder is there to keep it, for the project; the client lists rules and
removes the ones it kept. A rule of a file is removed in the file.

## Trust

A project's file comes with the repository, so until you trust the folder it can only make a session stricter: its
`reject` and `ask` rules hold, and its servers, `allow` rules and hooks wait. The client is told with a
`trust_changed` event what the file asks for, and answers with the hash of what it showed. Trust holds for that
content: when the file, or a file in the folder that one of its hooks or servers names, changes, the folder asks again.
Trust is kept with your data, never in the project.

## Hooks

A hook is a command, run in the session's folder at `session_start`, `prompt_submit`, `before_tool`, `after_tool` or
`turn_end`. It gets one JSON object on standard input: `hook`, `session_id`, `cwd`, `folders`, and by event `prompt`,
`tool` (`name`, `call_id`, `arguments`), `status` and `result`, or `stop_reason`. `tools` limits it to some tools and
`timeout` is in seconds. Its environment has no provider key and no declared secret.

A `before_tool` hook that ends with status 2 blocks the call, and what it wrote to standard error is what the model is
told. A hook that fails in another way, or takes too long, blocks as well, unless your own file says
`"on_failure": "continue"`. A hook cannot change a call or allow one. The other hooks only report; every run is a
`hook_run` event.
