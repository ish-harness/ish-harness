---
id: headless-and-ci
title: Headless Execution and JSON Output
slug: /coding-cli/headless-and-ci
---

import Tabs from '@theme/Tabs';
import TabItem from '@theme/TabItem';

# Headless Execution and JSON Output

Run a non-interactive task in CI or from any runner that drives a CLI agent with `ish code run`. A headless run never prompts: every
tool runs automatically, the task text is passed to the model exactly as written (no `@path` expansion), and the
agent makes no network call except to the model.

```bash
export OPENAI_API_KEY="..."
ish code run \
  --task-file ./task.md \
  --workspace ./workspace \
  --model gpt-4o-mini \
  --mode auto \
  --output-format json
```

`--task-file -` reads the task from standard input.

## Options

Every setting has a flag and an `ISH_*` variable of the same meaning; the flag wins.

| Flag | Variable | Default | Notes |
| --- | --- | --- | --- |
| `--model` | `ISH_MODEL` | `OPENAI_MODEL`, `AZURE_AI_MODEL`, then `gpt-4o-mini` | Passed as given: no `openai:`, `anthropic:` or `gemini:` prefix is stripped. |
| `--base-url` | `ISH_BASE_URL` | the provider's endpoint | |
| `--api-key-env` | `ISH_API_KEY_ENV` | the provider's usual variable | The *name* of the variable holding the key; the key itself is never a flag. |
| `--provider-api` | `ISH_PROVIDER_API` | `chat-completions` | `chat-completions`, `responses`, `anthropic` or `gemini`. |
| `--effort` | `ISH_EFFORT` | none (no effort field sent) | Any string on Chat Completions and Responses; on Anthropic and Gemini only the accepted values, otherwise exit status 2 before any request. |
| `--context-window` | `ISH_CONTEXT_WINDOW` | built-in table, else unknown | Unknown means no window trigger (overflow recovery only). |
| `--max-output-tokens` | `ISH_MAX_OUTPUT_TOKENS` | built-in table, else unknown | Unknown sends no `max_tokens` (Anthropic requires one: 8,192). |
| `--images` | `ISH_IMAGES` | built-in table, else `off` | `on` or `off`. |
| `--config-dir` | `ISH_CONFIG_DIR` | a fresh folder only its owner can read, removed when the run ends | Nothing is read from `$HOME`, with one exception: when no variable holds the model key, the key that `ish code login` stored is read (the system's key store, or `credentials.json` in this folder, else in ish's per-user data folder). |
| `--trajectory` | `ISH_TRAJECTORY` | none | ATIF-v1.7 trajectory, replaced by a rename after every tool result and every step, so the file is a whole document at every moment (also after an interrupt), and a reader that opened it reads that document as long as no more than two later writes happen meanwhile. After a kill, `<path>.ish-prev` and `<path>.ish-next` stay beside the trajectory until the next run at that path. See [Trajectory](#trajectory). |
| `--log-dir` | `ISH_LOG_DIR` | none | Logs go to files here, never through `tee`. |
| `--isolated` | | off | The host's statement that the run is inside a container. Checked: refused unless `/.dockerenv`, `/run/.containerenv` or a docker, containerd, kubepods or podman cgroup path exists; `--isolated=force` skips the check for VMs. |
| `--sandbox` | `ISH_SANDBOX` | `off` for `run` and `eval` | `workspace` (commands write only in the workspace and have no network), `workspace_network`, `container`, `container_network` or `off`. Where the system has no sandbox the run goes on without (not for `container` and `container_network`) and `warnings` says `sandbox: not_enforced`. See [the command sandbox](./sandboxing-and-safety.md#command-sandbox). |
| `--sandbox-image` | `ISH_SANDBOX_IMAGE` | `buildpack-deps:bookworm` | The image of `--sandbox container` and `container_network`; an error without one of them. When no container can be started the run ends with exit code 2 and `sandbox_unavailable`, and nothing runs. See [commands in a container](./sandboxing-and-safety.md#commands-in-a-container). |
| `"<prompt>"` or `--task-file PATH` | | none | Use one, not both. A prompt that begins with `-` goes last, after `--`: `ish code run [options] -- "- fix the list"`. |
| `--workspace`, `-w` | | current directory | Root for the workspace tools. |
| `--mode` | | `auto` | `auto` or `readonly` (`ask` needs a terminal and is refused). Each mode has one spelling; any other value is exit status 2. |
| `--output-format` | | `text` | `json` prints one line, the JSON result. |
| `--max-turns` | | none | The last allowed turn tells the model to summarise. |
| `--planner`, `--subagents`, `--skills`, `--context-tools` | | off | Extra tools; the default request carries only `bash`, `read`, `edit` and `write`. |

With `--provider-api chat-completions`, images that tools return are sent in a user message after the tool results,
because a tool message of that API carries text only. The request then ends with a user message. Some chat templates of
self-hosted models drop the reasoning of the turns before the last user message, so the model may not see its earlier
reasoning after it read an image, although ish sends it. The other wire APIs carry the images in the tool result or beside it in
the same message.

`ish code settings --format json` takes the same flags and variables and prints what the run would do: preset, prompt
and its hash, tools, every default with its value, the wire API, network use and trajectory format, each entry with a
`file:line` reference into this repository. The references are read from the source files the binary embeds when it
is built: in an `ish-harness` checkout from the checkout, and in a build of the published crates
(`cargo install ish-cli`) from the unpacked packages of the same version, so both report every entry's `"source"`.
The base URL is printed without credentials (`user:password@`) and without its query string.

## Result and exit status

With `--output-format json`, standard output holds one line, the JSON result, and nothing else: `answer`,
`stop_reason`, `turns`, `usage` (`prompt_tokens`, `completion_tokens`, `reasoning_tokens`, `total_tokens`, `cost_usd`,
`cost_is_estimate`, `cost_estimate_complete`), `tool_calls`, `background_jobs`, `warnings`, `duration_ms`,
`exit_status` and `version`, plus `error` (`code`, `message`) when the run failed. A run that fails before it starts has the same fields, with nothing used. With the default text format the answer streams to standard output and the same line is
written to `<log dir>/result.json`, or, when there is no log dir, is the last line on standard error.

| Status | `error.code` | Meaning |
| --- | --- | --- |
| 0 | none | The run finished, whatever the stop reason (`end_turn`, `empty_final`, `max_turns`, `length_error`, `refusal`). |
| 1 | `storage_error` | A session history or checkpoint could not be written or read. A trace that cannot be written to `--db` does not fail the run. |
| 1 | `tool_error` | A tool failed in a way the run cannot continue from. |
| 1 | `budget_exceeded` | A token or cost budget stopped the run. |
| 1 | `guardrail_violation` | A guardrail stopped the run. |
| 1 | `internal_error` | The run loop itself failed (not a tool, the store or the provider). |
| 2 | `usage_error` | Bad command line: an unknown command or flag, a missing or empty prompt, an unknown `--mode`. |
| 2 | `configuration_error` | Bad configuration: an unknown model setting, `--mode ask`, an unusable workspace (the message names the folder). Nothing was sent to the provider. |
| 2 | `auth_required` | No model key: the message names the variables ish looked for. Nothing was sent to the provider. |
| 3 | `provider_error` | Provider failure after retries, or an answer that does not fit the requested schema. |
| 4 | `context_overflow` | The request does not fit the model's context window. |
| 130 | `interrupted` | Interrupted by a signal. |

The code comes from the kind of the failure, never from the text of its message.

A run that failed or was interrupted still reports what it used until then: `turns`, `usage`, `tool_calls`, and for an
interrupted run the partial `answer`. For a failed run `stop_reason` is the error code; for an interrupted run it is
`cancelled`. A run that had already finished when the signal came is reported as finished. The trajectory's
`final_metrics` carry the same numbers and `extra.error`.

The first SIGINT or SIGTERM (on Windows Ctrl-C, Ctrl-Break or the console closing) cancels the run: the command it
was waiting for is stopped, the result line and the trajectory are written, and ish exits with 130. On that first
signal ish prints `ish code: interrupted; ending the run (a second signal exits at once)` on standard error. A second
signal ends ish at once with 130, also when the run cannot end by itself (its output is a pipe nobody reads).

Each run has its own ids: the session id `ish-<id>` (the trajectory's `session_id`) and the run id `ish-code-<id>`
(the trace row with `--db`), where `<id>` is the start time in nanoseconds and 64 random bits, both in hexadecimal.
Two runs never share them, also when they have the same process id in two containers and one `--db` file.

A model call can add these to `warnings`, each with a `code` and a `message`:

| `code` | Meaning |
| --- | --- |
| `temperature_dropped` | The configured temperature was not sent: the model accepts only 1. |
| `thinking_skipped` | Thinking was not sent: the message says why. |
| `thinking_dropped` | Thinking blocks were left out because the history before them was rewritten. |
| `small_window` | The context window is below 16,384 tokens: no compaction ahead of time, only after an overflow. |
| `usage_missing` | The provider reports no prompt tokens: requests are counted from their size in bytes, which can bring compaction earlier. |
| `ceiling_unattainable` | The compaction ceiling cannot be met in this run: only the window triggers a compaction. |

A warning in `warnings` that starts with `the trajectory was not fully written:` means a write of the trajectory file
failed; the file may then be older than the end of the run.

## Trajectory

The trajectory file is created with the permissions the umask of the process leaves; it holds what the model saw and
said, so set the umask or the folder where others must not read it.

`--trajectory` writes the run in the public Agent Trajectory Interchange Format, `schema_version` `ATIF-v1.7`:

- One step per model reply: the reply's text, reasoning, all of its tool calls and their results are one `agent`
  step. The first step is the task (`user`).
- A subagent's run is a trajectory of its own. When the subagent ends it is written once to
  `<trajectory>.subagents/<n>-<name>.json` beside the trajectory file, and the result of the call that started it
  refers to it with `subagent_trajectory_ref: [{"trajectory_id": ..., "session_id": ..., "trajectory_path": ...}]`
  (`trajectory_path` is relative to the trajectory file's folder). When the run ends, also after an interrupt, the
  subagent trajectories are embedded in the root's `subagent_trajectories` as well, so the finished file is complete
  without the folder; until then a reference resolves through its file. Files an earlier run left in that folder
  are removed when a run starts. Inside a subagent's trajectory a tool result is the view the subagent's model saw,
  and its replayed steps carry no timestamp.
- A model call that is retried (a 429, a 5xx, a broken stream) leaves the steps before it as they are; text that
  follows a reply whose tool call did not run is a step of its own.
- A tool result is stored whole up to 16 MiB, read from the file its output was stored in, not from the shortened
  view the model saw. Above 16 MiB the step holds that view, and the step's `extra.raw_output_paths` names, by call
  id, the file with the whole output (kept in `--log-dir`, or in `<trajectory>.tool-output/` beside the trajectory
  when there is no log dir).
- `final_metrics` holds the totals, with the stop reason in `extra.stop_reason`.

## Modes

- `auto` allows writes and host-shell execution without asking. Use a disposable workspace.
- `readonly` mounts `read`, `grep` and `glob` only.

## Programmatic headless runs across SDKs

Each SDK can run one bounded agent task and print JSON:

- `max_turns` caps the turn count.
- `max_cost_usd` caps spend. The Rust core accepts it only with the model's
  per-token prices and a `cost_rate_provenance` record (source, revision,
  expiry), so the examples set both.
- The agent gets two read-only repository tools, `read_file` and `search_files`, built on the
  sandbox's `read_file` and `grep`, so it can never mutate the workspace.

<Tabs groupId="language">
<TabItem value="python" label="Python" default>

```python
import json
import time

from ish import Agent, ModelConfig, Sandbox, Tool, types

sandbox = Sandbox(root_dir=".")


def read_file(arguments, cancellation):
    return sandbox.read_file(arguments["path"])


def search_files(arguments, cancellation):
    return sandbox.grep(arguments["query"])


agent = Agent(
    name="ci_runner",
    model_config=ModelConfig(name="gpt-4o-mini"),
    instructions="Inspect the repo and respond concisely.",
    tools=[
        Tool("read_file", "Read a repository file.", "path: string", read_file, read_only=True),
        Tool("search_files", "Search repository files for text.", "query: string", search_files, read_only=True),
    ],
    max_turns=6,
    # A cost budget needs prices plus their provenance; stale prices are rejected.
    max_cost_usd=0.50,
    prompt_cost_per_million_tokens=0.15,
    completion_cost_per_million_tokens=0.60,
    cost_rate_provenance=types.CostRateProvenance(
        source="openai-pricing", revision="2026-12", expires_at_unix=time.time() + 86400,
    ),
)
response = agent.run("Summarize repository status and open TODOs.")
print(json.dumps({"content": response.content}))
sandbox.close()
```

</TabItem>
<TabItem value="typescript" label="TypeScript">

```typescript
import { Agent, Sandbox, Tool } from "ish-harness";

const sandbox = new Sandbox({ root_dir: "." });
try {
  const readFile = (args: Record<string, unknown>) => sandbox.readFile(String(args.path));
  const searchFiles = (args: Record<string, unknown>) => sandbox.grep(String(args.query));

  const agent = new Agent({
    name: "ci_runner",
    model_config: { name: "gpt-4o-mini" },
    instructions: "Inspect the repo and respond concisely.",
    tools: [
      new Tool("read_file", "Read a repository file.", "path: string", readFile, { read_only: true }),
      new Tool("search_files", "Search repository files for text.", "query: string", searchFiles, { read_only: true }),
    ],
    max_turns: 6,
    // A cost budget needs prices plus their provenance; stale prices are rejected.
    max_cost_usd: 0.5,
    prompt_cost_per_million_tokens: 0.15,
    completion_cost_per_million_tokens: 0.6,
    cost_rate_provenance: { source: "openai-pricing", revision: "2026-12", expires_at_unix: Date.now() / 1000 + 86400 },
  });
  const response = await agent.runAsync("Summarize repository status and open TODOs.");
  console.log(JSON.stringify({ content: response.content }));
} finally {
  sandbox.close();
}
```

</TabItem>
<TabItem value="rust" label="Rust">

```rust
use ish_harness::errors::Error;
use ish_harness::types::CostRateProvenance;
use ish_harness::{Agent, Cancellation, ModelConfig, Sandbox, SandboxOptions, Tool};
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

type Args = Map<String, Value>;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir("."))?;
    let reader = sandbox.clone();
    let searcher = sandbox.clone();
    let read_file = move |args: Args, _: Cancellation| -> Result<String, Error> {
        reader.read_file(args["path"].as_str().unwrap_or_default())
    };
    let search_files = move |args: Args, _: Cancellation| -> Result<String, Error> {
        searcher.grep(args["query"].as_str().unwrap_or_default())
    };

    let expires = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64() + 86_400.0;
    let agent = Agent::new()
        .name("ci_runner")
        .model_config(ModelConfig::new().name("gpt-4o-mini"))
        .instructions("Inspect the repo and respond concisely.")
        .tools([
            Tool::new("read_file", "Read a repository file.", "path: string", read_file).read_only(true),
            Tool::new("search_files", "Search repository files for text.", "query: string", search_files).read_only(true),
        ])
        .max_turns(6)
        // A cost budget needs prices plus their provenance; stale prices are rejected.
        .max_cost_usd(0.50)
        .prompt_cost_per_million_tokens(0.15)
        .completion_cost_per_million_tokens(0.60)
        .cost_rate_provenance(
            CostRateProvenance::new().source("openai-pricing").revision("2026-12").expires_at_unix(expires),
        );
    let response = agent.run_async("Summarize repository status and open TODOs.").await?;
    println!("{}", json!({ "content": response.content }));
    sandbox.close()?;
    Ok(())
}
```

</TabItem>
<TabItem value="go" label="Go">

```go
package main

import (
	"encoding/json"
	"fmt"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func main() {
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: new(".")})
	if err != nil {
		panic(err)
	}
	defer sandbox.Close()

	readFile := func(args map[string]any, _ *ish.Cancellation) (any, error) {
		return sandbox.ReadFile(fmt.Sprint(args["path"]))
	}
	searchFiles := func(args map[string]any, _ *ish.Cancellation) (any, error) {
		return sandbox.Grep(fmt.Sprint(args["query"]))
	}

	agent := ish.Agent{
		Name:         new("ci_runner"),
		ModelConfig:  &ish.ModelConfig{Name: new("gpt-4o-mini")},
		Instructions: new("Inspect the repo and respond concisely."),
		Tools: []ish.Tool{
			{Name: "read_file", Description: "Read a repository file.", Parameters: "path: string", Function: readFile, ReadOnly: new(true)},
			{Name: "search_files", Description: "Search repository files for text.", Parameters: "query: string", Function: searchFiles, ReadOnly: new(true)},
		},
		MaxTurns: new(6),
		// A cost budget needs prices plus their provenance; stale prices are rejected.
		MaxCostUsd:                     new(0.50),
		PromptCostPerMillionTokens:     new(0.15),
		CompletionCostPerMillionTokens: new(0.60),
		CostRateProvenance: types.CostRateProvenance{
			Source:        "openai-pricing",
			Revision:      "2026-12",
			ExpiresAtUnix: float64(time.Now().Add(24 * time.Hour).Unix()),
		},
	}
	res, err := agent.Run("Summarize repository status and open TODOs.")
	if err != nil {
		panic(err)
	}
	encoded, _ := json.Marshal(map[string]string{"content": res.Content})
	fmt.Println(string(encoded))
}
```

</TabItem>
<TabItem value="csharp" label="C#">

```csharp
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Types;

using var sandbox = new Sandbox(rootDir: ".");

object ReadFile(JsonObject args, Cancellation c) => sandbox.ReadFile((string)args["path"]!);
object SearchFiles(JsonObject args, Cancellation c) => sandbox.Grep((string)args["query"]!);

var agent = new Agent
{
    Name = "ci_runner",
    ModelConfig = new ModelConfig { Name = "gpt-4o-mini" },
    Instructions = "Inspect the repo and respond concisely.",
    Tools =
    [
        new Tool("read_file", "Read a repository file.", "path: string", ReadFile, readOnly: true),
        new Tool("search_files", "Search repository files for text.", "query: string", SearchFiles, readOnly: true),
    ],
    MaxTurns = 6,
    // A cost budget needs prices plus their provenance; stale prices are rejected.
    MaxCostUsd = 0.50,
    PromptCostPerMillionTokens = 0.15,
    CompletionCostPerMillionTokens = 0.60,
    CostRateProvenance = new CostRateProvenance
    {
        Source = "openai-pricing",
        Revision = "2026-12",
        ExpiresAtUnix = DateTimeOffset.UtcNow.AddDays(1).ToUnixTimeSeconds(),
    },
};
var response = agent.Run("Summarize repository status and open TODOs.");
Console.WriteLine(JsonSerializer.Serialize(new { content = response.Content }));
```

</TabItem>
<TabItem value="java" label="Java">

```java
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.Agent;
import io.github.ishharness.Cancellation;
import io.github.ishharness.ModelConfig;
import io.github.ishharness.Sandbox;
import io.github.ishharness.SandboxOptions;
import io.github.ishharness.Tool;
import io.github.ishharness.types.CostRateProvenance;
import java.time.Duration;
import java.time.Instant;
import java.util.List;

public class HeadlessCi {
  public static void main(String[] args) {
    var mapper = new ObjectMapper();
    try (var sandbox = new Sandbox(new SandboxOptions().withRootDir("."))) {
      var readFile =
          new Tool("read_file", "Read a repository file.", "path: string",
                  (ObjectNode a, Cancellation c) -> sandbox.readFile(a.get("path").asText()))
              .withReadOnly(true);
      var searchFiles =
          new Tool("search_files", "Search repository files for text.", "query: string",
                  (ObjectNode a, Cancellation c) -> sandbox.grep(a.get("query").asText()))
              .withReadOnly(true);

      var agent =
          new Agent()
              .withName("ci_runner")
              .withModelConfig(new ModelConfig().withName("gpt-4o-mini"))
              .withInstructions("Inspect the repo and respond concisely.")
              .withTools(List.of(readFile, searchFiles))
              .withMaxTurns(6L)
              // A cost budget needs prices plus their provenance; stale prices are rejected.
              .withMaxCostUsd(0.50)
              .withPromptCostPerMillionTokens(0.15)
              .withCompletionCostPerMillionTokens(0.60)
              .withCostRateProvenance(
                  new CostRateProvenance()
                      .withSource("openai-pricing")
                      .withRevision("2026-12")
                      .withExpiresAtUnix((double) Instant.now().plus(Duration.ofDays(1)).getEpochSecond()));

      var response = agent.run("Summarize repository status and open TODOs.");
      System.out.println(mapper.createObjectNode().put("content", response.getContent()));
    }
  }
}
```

</TabItem>
</Tabs>
