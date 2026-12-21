---
id: ide-integration
title: IDE Integration (ACP)
slug: /coding-cli/ide-integration
---

import Tabs from '@theme/Tabs';
import TabItem from '@theme/TabItem';

# IDE Integration (ACP)

Connect editors and IDE extensions to `ish` through the **Agent Client
Protocol (ACP)**: newline-delimited JSON-RPC over stdio.

## Launch the ACP stdio server (CLI)

`ish code` provides an ACP server entrypoint:

```bash
ish code serve-acp --workspace . --model gpt-4o-mini
```

## Programmatic ACP stdio loop

Embed the same Rust-backed ACP session protocol in your own stdio daemon or
editor bridge:

- `AcpServer` in every SDK, created with no arguments (`new AcpServer()`, `AcpServer::new()`, `&ish.AcpServer{}` in Go).
- Each line read from stdin is one JSON-RPC message; `serve_rpc` answers it with one reply to write as one line.
- Rust answers the protocol itself. For a `session/prompt` turn it calls the tool named `agent_prompt` that you pass
  in the tools list, with the prompt and session id, and sends the string you return back as the turn's response. A tool that
  fails ends only that turn, as a JSON-RPC error; the loop keeps serving.

<Tabs groupId="language">
<TabItem value="python" label="Python" default>

```python
import json
import sys

from ish import AcpServer, Agent, Tool


def agent_prompt(arguments, cancellation):
    # Rust hands over the prompt of each ACP `session/prompt` turn; the answer is the turn's text.
    agent = Agent(name="ide_agent", model="gpt-4o-mini")
    return agent.run(arguments["prompt"], cancellation=cancellation).content


prompt_tool = Tool("agent_prompt", "Answer one ACP prompt turn.", "prompt: string", agent_prompt)

with AcpServer() as server:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        reply = server.serve_rpc(line, [prompt_tool])
        print(json.dumps(reply), flush=True)
```

</TabItem>
<TabItem value="typescript" label="TypeScript">

```typescript
import { createInterface } from "node:readline";
import { AcpServer, Agent, AsyncTool } from "ish-harness";

// Rust hands over the prompt of each ACP `session/prompt` turn; the answer is the turn's text.
const agentPrompt = async (args: Record<string, unknown>) => {
  const agent = new Agent({ name: "ide_agent", model: "gpt-4o-mini" });
  return (await agent.runAsync(String(args.prompt))).content;
};
const promptTool = new AsyncTool("agent_prompt", "Answer one ACP prompt turn.", "prompt: string", agentPrompt);

const server = new AcpServer();
try {
  for await (const line of createInterface({ input: process.stdin })) {
    if (!line.trim()) continue;
    const reply = await server.serveRpcAsync(line.trim(), [promptTool]);
    console.log(JSON.stringify(reply));
  }
} finally {
  server.close();
}
```

</TabItem>
<TabItem value="rust" label="Rust">

```rust
use ish_harness::errors::Error;
use ish_harness::{AcpServer, Agent, Cancellation, Tool};
use serde_json::{Map, Value};
use std::io::BufRead;

// Rust hands over the prompt of each ACP `session/prompt` turn; the answer is the turn's text.
fn agent_prompt(args: Map<String, Value>, _: Cancellation) -> Result<String, Error> {
    let agent = Agent::new().name("ide_agent").model("gpt-4o-mini");
    Ok(agent.run(args["prompt"].as_str().unwrap_or_default())?.content)
}

fn main() -> Result<(), Error> {
    let prompt_tool = Tool::new("agent_prompt", "Answer one ACP prompt turn.", "prompt: string", agent_prompt);
    let server = AcpServer::new();

    for line in std::io::stdin().lock().lines() {
        let line = line.expect("stdin is readable");
        if line.trim().is_empty() {
            continue;
        }
        let reply = server.serve_rpc(line.trim(), [&prompt_tool])?;
        println!("{reply}");
    }
    server.close()
}
```

</TabItem>
<TabItem value="go" label="Go">

```go
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Rust hands over the prompt of each ACP `session/prompt` turn; the answer is the turn's text.
func agentPrompt(args map[string]any, _ *ish.Cancellation) (any, error) {
	agent := ish.Agent{Name: new("ide_agent"), Model: "gpt-4o-mini"}
	response, err := agent.Run(fmt.Sprint(args["prompt"]))
	if err != nil {
		return nil, err
	}
	return response.Content, nil
}

func main() {
	promptTool := ish.Tool{Name: "agent_prompt", Description: "Answer one ACP prompt turn.", Parameters: "prompt: string", Function: agentPrompt}
	server := &ish.AcpServer{}
	defer server.Close()

	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 0, 1<<20), 16<<20)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		reply, err := server.ServeRpc(line, []ish.Tool{promptTool})
		if err != nil {
			panic(err)
		}
		encoded, _ := json.Marshal(reply)
		fmt.Println(string(encoded))
	}
	if err := scanner.Err(); err != nil {
		panic(err)
	}
}
```

</TabItem>
<TabItem value="csharp" label="C#">

```csharp
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;

// Rust hands over the prompt of each ACP `session/prompt` turn; the answer is the turn's text.
static object AgentPrompt(JsonObject args, Cancellation cancellation) =>
    new Agent { Name = "ide_agent", Model = "gpt-4o-mini" }.Run((string)args["prompt"]!, cancellation: cancellation).Content;

var promptTool = new Tool("agent_prompt", "Answer one ACP prompt turn.", "prompt: string", AgentPrompt);

using var server = new AcpServer();
string? line;
while ((line = Console.ReadLine()) != null)
{
    line = line.Trim();
    if (line.Length == 0)
    {
        continue;
    }
    var reply = server.ServeRpc(line, [promptTool]);
    Console.WriteLine(JsonSerializer.Serialize(reply));
}
```

</TabItem>
<TabItem value="java" label="Java">

```java
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.AcpServer;
import io.github.ishharness.Agent;
import io.github.ishharness.Cancellation;
import io.github.ishharness.Tool;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.util.List;

public class IdeServer {
  // Rust hands over the prompt of each ACP `session/prompt` turn; the answer is the turn's text.
  static Object agentPrompt(ObjectNode args, Cancellation cancellation) {
    var agent = new Agent().withName("ide_agent").withModel("gpt-4o-mini");
    return agent.run(args.get("prompt").asText()).getContent();
  }

  public static void main(String[] args) throws IOException {
    var mapper = new ObjectMapper();
    var promptTool = new Tool("agent_prompt", "Answer one ACP prompt turn.", "prompt: string", (arguments, cancellation) -> agentPrompt(arguments, cancellation));
    try (var server = new AcpServer();
        var input = new BufferedReader(new InputStreamReader(System.in))) {
      String line;
      while ((line = input.readLine()) != null) {
        if (line.isBlank()) {
          continue;
        }
        var reply = server.serveRpc(line.trim(), List.of(promptTool));
        System.out.println(mapper.writeValueAsString(reply));
      }
    }
  }
}
```

</TabItem>
</Tabs>
