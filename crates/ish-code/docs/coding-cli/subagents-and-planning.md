---
id: subagents-and-planning
title: Subagents and Planning
slug: /coding-cli/subagents-and-planning
---

import Tabs from '@theme/Tabs';
import TabItem from '@theme/TabItem';

# Subagents and Planning

For large repository changes, `ish` hands isolated sub-tasks to child agents
and tracks multi-step progress in a structured plan.

## CLI child agents and planning

In `ish code`, subagents and planning are off by default. `--subagents` adds a `task` tool that hands a sub-task to a
read-only child agent (`explorer` or `verifier`, each with `read`, `grep` and `glob`), and `--planner` adds the
`update_plan` tool; `--no-subagents` and `--no-planner` turn them off again. Use `/plan` in the interactive session to see the plan:

```bash
ish code --workspace . --subagents --planner
```

## Programmatic subagents and plans across SDKs

Every SDK pairs a structured plan with Rust-owned subagent delegation. Both are members of `Agent`:

| SDK | Plan | `update_plan` tool | Subagents |
| --- | --- | --- | --- |
| Python | `Plan()` | `Agent(plan=plan)` | `Agent(subagents=[Subagent(name, description, function)])` |
| TypeScript | `new Plan()` | `new Agent({ plan })` | `new Agent({ subagents: [new Subagent(name, description, fn)] })` |
| Rust | `Plan::new()?` | `Agent::new().plan(&plan)` | `Agent::new().subagents([Subagent::new(name, description, function)])` |
| Go | `ish.NewPlan()` | `ish.Agent{Plan: plan}` | `ish.Agent{Subagents: []ish.Subagent{{Name: ..., Description: ..., Function: ...}}}` |
| C# | `new Plan()` | `new Agent { Plan = plan }` | `new Agent { Subagents = [new Subagent(name, description, function)] }` |
| Java | `new Plan()` | `new Agent().withPlan(plan)` | `new Agent().withSubagents(List.of(new Subagent(name, description, function)))` |

A subagent is a plain function that receives the delegated `prompt`. Here it runs a child `Agent` with its own
instructions and turn limit.

<Tabs groupId="language">
<TabItem value="python" label="Python" default>

```python
from ish import Agent, Plan, Subagent

review_agent = Agent(model="gpt-4o-mini", instructions="Check proposed edits for edge cases.", max_turns=4)


def review(arguments, cancellation):
    return review_agent.run(arguments["prompt"]).content


plan = Plan()
plan.update_steps([
    {"id": "1", "title": "Review auth diff", "status": "in_progress"},
    {"id": "2", "title": "Run test suite", "status": "pending"},
])
print(plan.markdown())

lead = Agent(
    name="lead",
    model="gpt-4o-mini",
    instructions="Maintain a plan and delegate code reviews.",
    plan=plan,
    subagents=[Subagent("reviewer", "Review proposed edits for edge cases.", review)],
)
print(lead.run("Plan a security review for src/auth.py.").content)
```

</TabItem>
<TabItem value="typescript" label="TypeScript">

```typescript
import { Agent, Plan, Subagent } from "ish-harness";

const reviewAgent = new Agent({ model: "gpt-4o-mini", instructions: "Check proposed edits for edge cases.", max_turns: 4 });
const review = (args: Record<string, unknown>) => reviewAgent.run(String(args.prompt)).content;

const plan = new Plan();
plan.updateSteps([
  { id: "1", title: "Review auth diff", status: "in_progress" },
  { id: "2", title: "Run test suite", status: "pending" },
]);
console.log(plan.markdown());

const lead = new Agent({
  name: "lead",
  model: "gpt-4o-mini",
  instructions: "Maintain a plan and delegate code reviews.",
  plan,
  subagents: [new Subagent("reviewer", "Review proposed edits for edge cases.", review)],
});
console.log(lead.run("Plan a security review for src/auth.py.").content);
```

</TabItem>
<TabItem value="rust" label="Rust">

```rust
use ish_harness::errors::Error;
use ish_harness::types::PlanStepUpdate;
use ish_harness::{Agent, Cancellation, Plan, Subagent};
use serde_json::{Map, Value};

type Args = Map<String, Value>;

fn review(args: Args, _: Cancellation) -> Result<String, Error> {
    let reviewer = Agent::new().model("gpt-4o-mini").instructions("Check proposed edits for edge cases.").max_turns(4);
    Ok(reviewer.run(args["prompt"].as_str().unwrap_or_default())?.content)
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let plan = Plan::new()?;
    plan.update_steps([
        PlanStepUpdate::new().id("1").title("Review auth diff").status("in_progress"),
        PlanStepUpdate::new().id("2").title("Run test suite").status("pending"),
    ])?;
    println!("{:?}", plan.markdown()?);

    let lead = Agent::new()
        .name("lead")
        .model("gpt-4o-mini")
        .instructions("Maintain a plan and delegate code reviews.")
        .plan(&plan)
        .subagents([Subagent::new("reviewer", "Review proposed edits for edge cases.", review)]);
    println!("{}", lead.run("Plan a security review for src/auth.py.")?.content);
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

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

func review(args map[string]any, _ *ish.Cancellation) (any, error) {
	reviewer := ish.Agent{Model: "gpt-4o-mini", Instructions: new("Check proposed edits for edge cases."), MaxTurns: new(4)}
	response, err := reviewer.Run(fmt.Sprint(args["prompt"]))
	if err != nil {
		return nil, err
	}
	return response.Content, nil
}

func main() {
	plan := must(ish.NewPlan())
	must(plan.UpdateSteps([]types.PlanStepUpdate{
		{ID: "1", Title: "Review auth diff", Status: "in_progress"},
		{ID: "2", Title: "Run test suite", Status: "pending"},
	}))
	fmt.Println(must(plan.Markdown()))

	lead := ish.Agent{
		Name:         new("lead"),
		Model:        "gpt-4o-mini",
		Instructions: new("Maintain a plan and delegate code reviews."),
		Plan:         plan,
		Subagents:    []ish.Subagent{{Name: "reviewer", Description: "Review proposed edits for edge cases.", Function: review}},
	}
	fmt.Println(must(lead.Run("Plan a security review for src/auth.py.")).Content)
}
```

</TabItem>
<TabItem value="csharp" label="C#">

```csharp
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Types;

var reviewer = new Agent { Model = "gpt-4o-mini", Instructions = "Check proposed edits for edge cases.", MaxTurns = 4 };
object Review(JsonObject args, Cancellation c) => reviewer.Run((string)args["prompt"]!).Content;

var plan = new Plan();
plan.UpdateSteps([
    new() { Id = "1", Title = "Review auth diff", Status = "in_progress" },
    new() { Id = "2", Title = "Run test suite", Status = "pending" },
]);
Console.WriteLine(plan.Markdown());

var lead = new Agent
{
    Name = "lead",
    Model = "gpt-4o-mini",
    Instructions = "Maintain a plan and delegate code reviews.",
    Plan = plan,
    Subagents = [new Subagent("reviewer", "Review proposed edits for edge cases.", Review)],
};
Console.WriteLine(lead.Run("Plan a security review for src/auth.py.").Content);
```

</TabItem>
<TabItem value="java" label="Java">

```java
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import io.github.ishharness.types.*;
import java.util.List;

public class PlanAndSubagents {
  static Object review(ObjectNode args, Cancellation cancellation) {
    var reviewer =
        new Agent().withModel("gpt-4o-mini").withInstructions("Check proposed edits for edge cases.").withMaxTurns(4L);
    return reviewer.run(args.get("prompt").asText()).getContent();
  }

  public static void main(String[] args) {
    var plan = new Plan();
    plan.updateSteps(
        List.of(
            new PlanStepUpdate().withId("1").withTitle("Review auth diff").withStatus("in_progress"),
            new PlanStepUpdate().withId("2").withTitle("Run test suite").withStatus("pending")));
    System.out.println(plan.markdown());

    var lead =
        new Agent()
            .withName("lead")
            .withModel("gpt-4o-mini")
            .withInstructions("Maintain a plan and delegate code reviews.")
            .withPlan(plan)
            .withSubagents(
                List.of(new Subagent("reviewer", "Review proposed edits for edge cases.", (arguments, cancellation) -> review(arguments, cancellation))));
    System.out.println(lead.run("Plan a security review for src/auth.py.").getContent());
  }
}
```

</TabItem>
</Tabs>
