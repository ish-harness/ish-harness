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
ish code serve-acp --workspace . --model gpt-4o-mini --models gpt-4o
```

### Sign-in

The server takes the key from the provider's variable, else from what `ish code login` stored; a login made while the
server runs is found by the next turn.

- `initialize` lists one method per key variable (id `env_var:NAME`; `authenticate` checks that a key is there). A
  client that sends `clientCapabilities.auth.terminal` is also offered a `terminal` method: it runs the server's own
  command line with `--login` appended.
- `auth/status` says `authenticated`, `unauthenticated` or `not_required`, with where the key comes from.
  `auth/status_update` is sent when that changes. `logout` removes the stored key; a variable stays.
- Without a key, a session still opens and its prompt fails with error -32000.

### Model

Each session has a `model` option (category `model`): the model of `--model` and those of `--models` / `ISH_MODELS`.
`session/set_config_option` changes it from the next turn, the history stays, and `session/load` restores it while the
model is still configured; when it is not, the session has the model of `--model` again and the answer
of `session/load` and a `config_changed` event say so.

### Failed prompts

When a turn fails, `session/prompt` answers with a JSON-RPC error. Its `data.details` has the `stop_reason`, the turn's
last event (`event`) and, in `ext`, the events of the turn that no update carried, such as `turn_start` and `error`.
A successful answer has them in `_meta.ish.ext`.

### Stored sessions

A session stays until the client deletes it with `session/delete`, which also removes its stored tool outputs. ish
deletes none on its own, so the storage grows until then. A session closed for being idle can be loaded again.

### Extensions

`initialize` lists the requests that ish adds to the protocol in `_meta.ish.methods` (such as `_ish/session/rules/list`)
and its notification `_ish/session_event` in `_meta.ish.notifications`. The notification carries the events that no standard message
has: between turns, and during a turn when a model call waits before it is tried again. The requests for rules, trust and folders are in
[settings files](./settings-files.md#from-a-client), the others in the guide to
[managing sessions](https://github.com/ish-harness/ish-harness/blob/main/docs/session-manage.md).

## Serve ACP from your own program

`Agent.serve_acp()` serves the same protocol from an agent you define: Rust reads JSON-RPC from the process's standard
input, answers on its standard output, and runs every ACP session on the agent's sessions (the same `AgentSession`s that
`Agent.start_session()` returns). It blocks until the client closes standard input. The one option, `auth_env_names`,
adds credential variable names to the ones the agent's provider reads (the `authMethods` of ACP `initialize`).

<Tabs groupId="language">
<TabItem value="python" label="Python" default>

```python
from ish import Agent

agent = Agent(name="ide_agent", model="openai:gpt-4o-mini")
agent.serve_acp()
```

</TabItem>
<TabItem value="typescript" label="TypeScript">

```typescript
import { Agent } from "ish-harness";

const agent = new Agent({ name: "ide_agent", model: "openai:gpt-4o-mini" });
agent.serveAcp();
```

</TabItem>
<TabItem value="rust" label="Rust">

```rust
use ish_harness::errors::Error;
use ish_harness::Agent;

fn main() -> Result<(), Error> {
    let agent = Agent::new().name("ide_agent").model("openai:gpt-4o-mini");
    agent.serve_acp()
}
```

</TabItem>
<TabItem value="go" label="Go">

```go
package main

import "github.com/ish-harness/ish-harness/sdks/go/ish"

func main() {
	agent := ish.Agent{Name: new("ide_agent"), Model: "openai:gpt-4o-mini"}
	if err := agent.ServeAcp(); err != nil {
		panic(err)
	}
}
```

</TabItem>
<TabItem value="csharp" label="C#">

```csharp
using Ish.Harness;

var agent = new Agent { Name = "ide_agent", Model = "openai:gpt-4o-mini" };
agent.ServeAcp();
```

</TabItem>
<TabItem value="java" label="Java">

```java
import io.github.ishharness.Agent;

public class IdeServer {
  public static void main(String[] args) {
    var agent = new Agent().withName("ide_agent").withModel("openai:gpt-4o-mini");
    agent.serveAcp();
  }
}
```

</TabItem>
</Tabs>

To pass `auth_env_names`: `agent.serve_acp(auth_env_names=["MY_KEY"])` in Python,
`agent.serveAcp({ auth_env_names: ["MY_KEY"] })` in TypeScript,
`agent.serve_acp_with(SessionServeAcpRequest::new().auth_env_names(["MY_KEY"]))` in Rust,
`agent.ServeAcpWith(types.SessionServeAcpRequest{AuthEnvNames: []string{"MY_KEY"}})` in Go,
`agent.ServeAcp(authEnvNames: ["MY_KEY"])` in C# and
`agent.serveAcp(new SessionServeAcpRequest().withAuthEnvNames(List.of("MY_KEY")))` in Java.

## Sessions without ACP

An editor bridge that speaks its own protocol drives the sessions directly. `Agent.start_session()` (options `mode`,
`cwd`, `mcp_servers`) and `Agent.load_session(session_id)` return an `AgentSession`: `prompt(text)` starts a turn and
returns its `AgentStream`, and the session also offers `cancel`, `answer_permission`, `set_mode`, `config` /
`set_config`, `jobs` / `end_job` and `events()` (the durable event log). `Agent.serve_http()` serves the same sessions
over HTTP with Server-Sent Events and returns an `AgentHttpServer` whose `address()` gives `host`, `port` and `url`.

<Tabs groupId="language">
<TabItem value="python" label="Python" default>

```python
from ish import Agent

agent = Agent(name="ide_agent", model="openai:gpt-4o-mini")
with agent.start_session() as session:
    with session.prompt("Summarize README.md") as stream:
        print(stream.result().content)
```

</TabItem>
<TabItem value="typescript" label="TypeScript">

```typescript
import { Agent } from "ish-harness";

const agent = new Agent({ name: "ide_agent", model: "openai:gpt-4o-mini" });
const session = agent.startSession();
try {
  const stream = session.prompt("Summarize README.md");
  try {
    console.log(stream.result().content);
  } finally {
    stream.close();
  }
} finally {
  session.close();
}
```

</TabItem>
<TabItem value="rust" label="Rust">

```rust
use ish_harness::errors::Error;
use ish_harness::Agent;

fn main() -> Result<(), Error> {
    let agent = Agent::new().name("ide_agent").model("openai:gpt-4o-mini");
    let session = agent.start_session()?;
    let stream = session.prompt("Summarize README.md")?;
    println!("{}", stream.result()?.content);
    stream.close()?;
    session.close()
}
```

</TabItem>
<TabItem value="go" label="Go">

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func main() {
	agent := ish.Agent{Name: new("ide_agent"), Model: "openai:gpt-4o-mini"}
	session, err := agent.StartSession()
	if err != nil {
		panic(err)
	}
	defer session.Close()
	stream, err := session.Prompt("Summarize README.md")
	if err != nil {
		panic(err)
	}
	defer stream.Close()
	result, err := stream.Result()
	if err != nil {
		panic(err)
	}
	fmt.Println(result.Content)
}
```

</TabItem>
<TabItem value="csharp" label="C#">

```csharp
using Ish.Harness;

var agent = new Agent { Name = "ide_agent", Model = "openai:gpt-4o-mini" };
using var session = agent.StartSession();
using var stream = session.Prompt("Summarize README.md");
Console.WriteLine(stream.Result().Content);
```

</TabItem>
<TabItem value="java" label="Java">

```java
import io.github.ishharness.Agent;

public class IdeSession {
  public static void main(String[] args) {
    var agent = new Agent().withName("ide_agent").withModel("openai:gpt-4o-mini");
    try (var session = agent.startSession();
        var stream = session.prompt("Summarize README.md")) {
      System.out.println(stream.result().getContent());
    }
  }
}
```

</TabItem>
</Tabs>
