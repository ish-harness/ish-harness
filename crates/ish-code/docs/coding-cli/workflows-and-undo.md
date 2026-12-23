---
id: workflows-and-undo
title: Session Controls and Recovery
slug: /coding-cli/workflows-and-undo
---

import Tabs from '@theme/Tabs';
import TabItem from '@theme/TabItem';

# Session Controls and Recovery

Long coding sessions rely on fast rollback and durable checkpoints, so an
interrupted run can resume cleanly.

## `/undo`

Inside the `ish code` interactive session, `/undo` restores the session's checkpoint of the latest turn that is still
shown: the files and the conversation go back to what they were before it. It needs no Git repository and works after
`--resume`. See [Undo checkpoints](interactive-repl.md#undo-checkpoints).

## Other session commands

- `/compact [instructions]` — have the model summarise the older conversation; the instructions say what the summary must keep.
- `/clear` — start a new conversation; the one before stays stored.

`ish code --resume ID` goes on with a stored conversation; the ID is printed when a session ends.

## Programmatic checkpoints and state recovery

Workspace undo is the restore of a session checkpoint. Run checkpoints live in the Rust core and
are stored in SQLite WAL storage:

1. Give the `Agent` a `Persistence` store and pass `checkpoint_run_id` to `run`: the run writes its checkpoints under that id.
2. If the run stopped mid-step, start it again with the same `checkpoint_run_id` and `resume_checkpoint` set. The core
   resumes from the stored checkpoint.

Both are per-run options of `run` (the `AgentRunRequest` overrides), so one agent value serves every run.

<Tabs groupId="language">
<TabItem value="python" label="Python" default>

```python
from ish import Agent, Persistence

agent = Agent(model="gpt-4o-mini", persistence=Persistence(path="checkpoints.db"))
print(agent.run("Refactor src/auth.py.", checkpoint_run_id="cli-run-1").content)
# After an interruption: agent.run("Refactor src/auth.py.", checkpoint_run_id="cli-run-1", resume_checkpoint=True)
```

</TabItem>
<TabItem value="typescript" label="TypeScript">

```typescript
import { Agent, Persistence } from "ish-harness";

const agent = new Agent({ model: "gpt-4o-mini", persistence: new Persistence({ path: "checkpoints.db" }) });
console.log(agent.run("Refactor src/auth.py.", { checkpoint_run_id: "cli-run-1" }).content);
// After an interruption: agent.run("Refactor src/auth.py.", { checkpoint_run_id: "cli-run-1", resume_checkpoint: true })
```

</TabItem>
<TabItem value="rust" label="Rust">

```rust
use ish_harness::errors::Error;
use ish_harness::types::AgentRunRequest;
use ish_harness::{Agent, Persistence, PersistenceOptions};

fn main() -> Result<(), Error> {
    let persistence = Persistence::new(PersistenceOptions::new().path("checkpoints.db"))?;
    let agent = Agent::new().model("gpt-4o-mini").persistence(&persistence);
    let first = agent.run_with("Refactor src/auth.py.", AgentRunRequest::new().checkpoint_run_id("cli-run-1"))?;
    println!("{}", first.content);
    // After an interruption: AgentRunRequest::new().checkpoint_run_id("cli-run-1").resume_checkpoint(true)
    Ok(())
}
```

</TabItem>
<TabItem value="go" label="Go">

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func main() {
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{Path: "checkpoints.db"})
	if err != nil {
		panic(err)
	}
	defer persistence.Close()
	agent := ish.Agent{Model: "gpt-4o-mini", Persistence: persistence}
	first, err := agent.RunWith("Refactor src/auth.py.", types.AgentRunRequest{CheckpointRunID: new("cli-run-1")})
	if err != nil {
		panic(err)
	}
	fmt.Println(first.Content)
	// After an interruption: types.AgentRunRequest{CheckpointRunID: new("cli-run-1"), ResumeCheckpoint: new(true)}
}
```

</TabItem>
<TabItem value="csharp" label="C#">

```csharp
using Ish.Harness;

using var persistence = new Persistence(path: "checkpoints.db");
var agent = new Agent { Model = "gpt-4o-mini", Persistence = persistence };
Console.WriteLine(agent.Run("Refactor src/auth.py.", checkpointRunId: "cli-run-1").Content);
// After an interruption: agent.Run("Refactor src/auth.py.", checkpointRunId: "cli-run-1", resumeCheckpoint: true)
```

</TabItem>
<TabItem value="java" label="Java">

```java
import io.github.ishharness.*;
import io.github.ishharness.types.*;

public class Checkpoints {
  public static void main(String[] args) {
    var persistence = new Persistence(new PersistenceOptions().withPath("checkpoints.db"));
    var agent = new Agent().withModel("gpt-4o-mini").withPersistence(persistence);
    var first = agent.run("Refactor src/auth.py.", new AgentRunRequest().withCheckpointRunId("cli-run-1"));
    System.out.println(first.getContent());
    // After an interruption: new AgentRunRequest().withCheckpointRunId("cli-run-1").withResumeCheckpoint(true)
  }
}
```

</TabItem>
</Tabs>
