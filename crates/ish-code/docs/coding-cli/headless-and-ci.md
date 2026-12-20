---
id: headless-and-ci
title: Headless Execution and JSON Output
slug: /coding-cli/headless-and-ci
---

import Tabs from '@theme/Tabs';
import TabItem from '@theme/TabItem';

# Headless Execution and JSON Output

Run a non-interactive task in CI with `ish-code run`. This example uses every
option that `run` accepts:

```bash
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

## Options

| Option | Default | Notes |
| --- | --- | --- |
| `"<prompt>"` or `--task-file PATH` | none | Use one, not both. `--task-file -` reads standard input. |
| `--workspace`, `-w` | current directory | Root for the workspace tools. |
| `--model` | `ISH_MODEL`, `OPENAI_MODEL`, `AZURE_AI_MODEL`, then `gpt-4o-mini` | Any OpenAI-compatible model name. |
| `--mode` | `auto` | `auto`, `ask` or `readonly`. |
| `--output-format` | `text` | `json` prints the serialized `AgentResult`. |
| `--subagents` / `--no-subagents` | on | Child-agent delegation. |
| `--planner` / `--no-planner` | on | Structured plan tool. |
| `--max-turns` | `25` | Turn limit for the run. |
| `--db` | none | SQLite persistence file for the run. |

## Modes in CI

- `auto` allows writes and host-shell execution without asking. Use a disposable workspace.
- `ask` declines gated operations in a headless run, because no reviewer can answer.
- `readonly` does not mount mutation or process tools.

## Provider settings

- `OPENAI_BASE_URL` selects another OpenAI-compatible endpoint.
- The CLI reads the key from `OPENAI_API_KEY` or `AZURE_AI_API_KEY`.

## JSON output

`--output-format json` writes one machine-readable JSON payload to stdout for
CI logs and later steps. It includes `"budget_exceeded"` errors when a budget
limit is reached. Diagnostics go to stderr, and failures exit nonzero.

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
