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

Inside the `ish code` interactive session, `/undo` restores the files of the Git workspace as they were just before
the latest agent turn: files the turn changed or deleted get their earlier content back, and the index file is put
back as it was (files Git ignores and the files of a nested repository are neither recorded nor restored). A file or
folder is deleted only when the session saw a `write` or `edit` call of the turn create it; any other path that is
new since the checkpoint, such as a file a command made or moved, is left in place and listed. Commits, branches and
stashes are not undone. `/undo` prints what it restored, removed, left in place and could not restore, and when
something could not be restored it keeps the checkpoint, so it can be run again.

`/undo` does not cover commits or branch changes the turn made, submodules and nested repositories, or a workspace
that is not in a Git repository. Your own edits to recorded files after the checkpoint are reverted with the turn's.
Files are written back byte for byte; a file over 100 MiB that would have to be copied, or one that cannot be read, is
not recorded and is listed. See [Undo checkpoints](interactive-repl.md#undo-checkpoints).

The checkpoint is a commit under `refs/ish/undo/` made from a temporary index, with a copy of the index file in the
Git folder, so taking it changes neither the working tree, the index, the stash list nor any file's modification
time. No checkpoint is taken in `readonly` mode. A session keeps the latest prompt's checkpoint and removes it when
it ends; what a killed session left is removed after seven days.

## Other session commands

- `/compact [instructions]` — have the model summarise the older conversation; the instructions say what the summary must keep.
- `/clear` — start a new conversation; the one before stays stored.

`ish code --resume ID` goes on with a stored conversation; the ID is printed when a session ends.

## Programmatic checkpoints and state recovery

Workspace undo lives in `ish code`. Run checkpoints live in the Rust core and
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
