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
| `--config-dir` | `ISH_CONFIG_DIR` | a fresh folder | Nothing is read from `$HOME`. |
| `--trajectory` | `ISH_TRAJECTORY` | none; `/logs/agent/trajectory.json` when isolated | ATIF trajectory, rewritten atomically after every step. |
| `--log-dir` | `ISH_LOG_DIR` | none; `/logs/agent` when isolated | Logs go to files here, never through `tee`. |
| `--isolated` | | off | The host's statement that the run is inside a container. Checked: refused unless `/.dockerenv`, `/run/.containerenv` or a docker, containerd, kubepods or podman cgroup path exists; `--isolated=force` skips the check for VMs. |
| `"<prompt>"` or `--task-file PATH` | | none | Use one, not both. |
| `--workspace`, `-w` | | current directory | Root for the workspace tools. |
| `--mode` | | `auto` | `auto` or `readonly` (`ask` needs a terminal and is refused). |
| `--output-format` | | `text` | `json` prints one line, the JSON result. |
| `--max-turns` | | none | The last allowed turn tells the model to summarise. |
| `--planner`, `--subagents`, `--skills`, `--context-tools` | | off | Extra tools; the default request carries only `bash`, `read`, `edit` and `write`. |

`ish code settings --format json` takes the same flags and variables and prints what the run would do: preset, prompt
and its hash, tools, every default with its value, the wire API, network use and trajectory format, each entry with a
`file:line` reference into this repository.

## Result and exit status

With `--output-format json`, standard output holds one line, the JSON result (`answer`, `stop_reason`, `turns`,
`usage`), and nothing else. With the default text format the answer streams to standard output and the same line is
written to `<log dir>/result.json`, or, when there is no log dir, is the last line on standard error.

| Status | Meaning |
| --- | --- |
| 0 | The run finished, whatever the stop reason (`end_turn`, `empty_final`, `max_turns`, `length_error`, `refusal`). |
| 2 | Bad configuration or usage. |
| 3 | Provider failure after retries. |
| 4 | `context_overflow`. |
| 130 | Interrupted by a signal. |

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
use ish_harness::{Agent, Cancellation, ModelConfig, Sandbox, Tool};
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

type Args = Map<String, Value>;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sandbox = Sandbox::new().root_dir(".");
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
	sandbox := &ish.Sandbox{RootDir: new(".")}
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

using var sandbox = new Sandbox { RootDir = "." };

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
import io.github.ishharness.Tool;
import io.github.ishharness.types.CostRateProvenance;
import java.time.Duration;
import java.time.Instant;
import java.util.List;

public class HeadlessCi {
  public static void main(String[] args) {
    var mapper = new ObjectMapper();
    try (var sandbox = new Sandbox().withRootDir(".")) {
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
