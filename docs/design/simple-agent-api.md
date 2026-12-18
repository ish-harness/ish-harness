# Design proposal: a simple `Agent` API generated from the Rust core

Status: proposal for review. Nothing here is implemented.
Target release: the release after 0.1.8 (see [Versioning](#7-migration-and-versioning)).

## 1. Problem

Since 0.1.4 every SDK is generated, identical in all six languages, and has zero hand-written code. The price was readability.
The smallest agent with one tool now needs eight symbols:

```python
from ish import AgentHandlers, AgentRunRequest, ClientOptions, HostTool, IshClient, ModelConfig, ProviderKind, ToolDescriptor, ToolHandler

def weather(name, arguments, cancellation):
    return f"Sunny in {arguments['city']}"

client = IshClient.open(ClientOptions())
response = client.agent_run(
    AgentRunRequest(
        agent_name="assistant",
        model=ModelConfig(provider=ProviderKind.OPENAI_CHAT, name="gpt-4o-mini"),
        system_prompt="Be concise.",
        user_prompt="What's the weather in Oslo?",
    ),
    AgentHandlers(tools=[HostTool(
        descriptor=ToolDescriptor(name="weather", description="Current weather for a city.",
                                  parameters={"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}),
        handler=ToolHandler.blocking(weather),
    )]),
)
client.close()
```

The hand-written 0.1.0 Python API said the same thing in four lines:

```python
from ish import Agent, tool

agent = Agent(name="assistant", instructions="Be concise.", model=model, tools=[tool(weather)])
result = await agent.run("What's the weather in Oslo?")
```

The 0.1.8 benchmark ports show the cost in practice: every adapter re-implements `tool(fn)` (a `descriptor(fn)` helper with
`inspect.signature`, a `host_tool(fn)` wrapper and a lambda that drops `name` and `cancellation`), opens and closes a client, and
creates a `ContextStore` by hand to get the 0.1.0 `Context()` blackboard.

The 0.1.0 API cannot come back as it was: it was hand-written Python, decided things in Python (signature parsing, model object
wrapping, lazy runner construction) and existed in one language. This proposal gets the same readability with the 0.1.8 rules
intact: **Rust decides, the generator writes all six SDKs identically, no hand-written SDK code, no compatibility shims.**

## 2. Summary of the proposal

1. A new facade **`Agent`**, owning a new Rust handle kind `agent`. Its constructor calls a new operation `agent.create` with
   `AgentOptions` (the run request without the prompt); Rust validates the definition once and keeps it. `run(prompt)` and
   `stream(prompt)` send only the prompt, the agent handle and an optional per-run override (`AgentRunRequest`); Rust layers the
   stored definition under it with the existing `agent.request.layer` rules.
2. A new generated type **`Tool`**: the descriptor and its handler in one value, built with `Tool.blocking(name, description,
   parameters, fn)` or `Tool.asynchronous(...)`. The function receives `(arguments, cancellation)`.
3. A **parameter shorthand** decided by Rust: `{"city": "string", "days": "integer?"}` expands to JSON Schema in Rust. No
   reflection in any SDK, so tools are written and behave the same in all six. No new host-ergonomics row.
4. **Handle-typed options**: `context=ContextStore`, `skills=SkillCatalog` take the facade object instead of a handle string,
   and `skill_paths=[...]` lets Rust build a catalog itself.
5. Four generator features, each a rule in `sdks/c/abi/facades.json` and emitted by every language emitter: an `agent` handle
   facade with **retained handlers**, **prompt-first methods**, **handle-typed members**, and the **`Tool` constructors**.
6. `IshClient`, `client.agent_run(...)`, `AgentRunRequest`, `AgentHandlers`, `HostTool` and `ToolDescriptor` stay exactly as
   they are: the `Agent` facade is generated on top of them, and they remain the full-control layer.

## 3. The proposed API in all six languages

All examples assume the client was opened once (`client`), and `weather` is the tool function. They are what the generator
would emit; only the case convention, construction syntax, async model and cleanup syntax differ, all of which are existing rows
of the host-ergonomics table in `sdks/README.md`.

### 3.1 Create an agent and run it (blocking)

**Python**

```python
from ish import Agent, AgentOptions, ClientOptions, IshClient, ModelConfig, Tool

def weather(arguments, cancellation):
    return f"Sunny in {arguments['city']}"

with IshClient.open(ClientOptions()) as client:
    with Agent(client, AgentOptions(
        name="assistant",
        model=ModelConfig.from_name("gpt-4o-mini"),
        instructions="Be concise.",
        tools=[Tool.blocking("weather", "Current weather for a city.", {"city": "string"}, weather)],
    )) as agent:
        result = agent.run("What's the weather in Oslo?")
        print(result.content)
```

**TypeScript**

```ts
import { Agent, IshClient, ModelConfig, Tool } from "ish-harness";

const weather = (args: any) => `Sunny in ${args.city}`;

using client = IshClient.open({});
using agent = new Agent(client, {
  name: "assistant",
  model: ModelConfig.fromName("gpt-4o-mini"),
  instructions: "Be concise.",
  tools: [Tool.blocking("weather", "Current weather for a city.", { city: "string" }, weather)],
});
const result = agent.run("What's the weather in Oslo?");
console.log(result.content);
```

**Go**

```go
weather := func(args any, _ *ish.Cancellation) (any, error) {
    return fmt.Sprintf("Sunny in %v", args.(map[string]any)["city"]), nil
}
client, err := ish.NewIshClient(ish.ClientOptions{})
if err != nil { return err }
defer client.Close()
agent, err := ish.NewAgent(client, ish.AgentOptions{
    Name:         ish.Ptr("assistant"),
    Model:        ish.Ptr(ish.ModelConfig{}.FromName("gpt-4o-mini")),
    Instructions: ish.Ptr("Be concise."),
    Tools:        []ish.Tool{ish.Tool{}.Blocking("weather", "Current weather for a city.", map[string]any{"city": "string"}, weather)},
})
if err != nil { return err }
defer agent.Close()
result, err := agent.Run("What's the weather in Oslo?", nil, nil)
```

**C#**

```csharp
using var client = IshClient.Open(new ClientOptions());
using var agent = new Agent(client, new AgentOptions {
    Name = "assistant",
    Model = ModelConfig.FromName("gpt-4o-mini"),
    Instructions = "Be concise.",
    Tools = [Tool.Blocking("weather", "Current weather for a city.", Json.Of(new { city = "string" }),
                           (args, _) => Json.Of($"Sunny in {args.GetProperty("city")}"))],
});
var result = agent.Run("What's the weather in Oslo?");
Console.WriteLine(result.Content);
```

**Java**

```java
try (var client = IshClient.open(new ClientOptions());
     var agent = new Agent(client, new AgentOptions()
         .withName("assistant")
         .withModel(ModelConfig.fromName("gpt-4o-mini"))
         .withInstructions("Be concise.")
         .withTools(List.of(Tool.blocking("weather", "Current weather for a city.", Json.of(Map.of("city", "string")),
             (args, cancel) -> Json.of("Sunny in " + args.get("city").asText())))))) {
    var result = agent.run("What's the weather in Oslo?");
    System.out.println(result.getContent());
}
```

**Rust** (`crates/ish-harness`)

```rust
let client = IshClient::open(ClientOptions::default())?;
let agent = Agent::new(&client, AgentOptions {
    name: Some("assistant".into()),
    model: Some(ModelConfig::from_name("gpt-4o-mini")),
    instructions: Some("Be concise.".into()),
    tools: vec![Tool::blocking("weather", "Current weather for a city.", json!({"city": "string"}),
        |args, _| Ok(json!(format!("Sunny in {}", args["city"]))))],
    ..Default::default()
})?;
let result = agent.run("What's the weather in Oslo?", None, None)?;
println!("{}", result.content);
```

`Json.Of` / `Json.of` stand for whatever JSON constructor the C# and Java SDKs already expose for an untyped member
(`JsonElement`, `JsonNode`); this proposal adds none. `ish.Ptr` is a new one-line generated generic in the Go SDK (today every
Go example defines its own `ptr`).

### 3.2 Method set of `Agent`

One row per method, identical in every SDK; the async forms follow the "Async model" row.

| Method | Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|---|
| construct | `Agent(client, options)` | `new Agent(client, options)` | `NewAgent(client, options)` | `new Agent(client, options)` | `new Agent(client, options)` | `Agent::new(&client, options)` |
| run | `run(prompt, request=None, cancellation=None)` | `run(prompt, request?, cancellation?)` | `Run(prompt, request, cancellation)` | `Run(prompt, request = default, cancellation = default)` | `run(prompt)` … `run(prompt, request, cancel)` | `run(prompt, request, cancel)` |
| run async | `run_async` | `runAsync` | `RunAsync` → `*Future` | `RunAsync` → `Task` | `runAsync` → `CompletableFuture` | `run_async` |
| stream | `stream(prompt, request=None, cancellation=None)` → `AgentStream` | same shape | same shape | same shape | same shape | same shape |
| stream async | `stream_async` | `streamAsync` | `StreamAsync` | `StreamAsync` | `streamAsync` | `stream_async` |
| options | `options` (the `AgentOptions` Rust stored, read back) | | | | | |
| close | `close()`, `with` | `close()`, `using` | `Close()`, `defer` | `Dispose()`, `using` | `close()`, try-with-resources | `Drop` |

`run` returns the existing `AgentRunResponse` and `stream` the existing `AgentStream`; nothing about results, events, errors or
cancellation changes.

### 3.3 Async

```python
result = await agent.run_async("What's the weather in Oslo?")           # Python
```
```ts
const result = await agent.runAsync("What's the weather in Oslo?");      // TypeScript
```
```go
result, err := agent.RunAsync("What's the weather in Oslo?", nil, nil).Wait()   // Go
```
```csharp
var result = await agent.RunAsync("What's the weather in Oslo?");       // C#
```
```java
var result = agent.runAsync("What's the weather in Oslo?").join();      // Java
```
```rust
let result = agent.run_async("What's the weather in Oslo?", None, None).await?;  // Rust
```

An asynchronous tool is `Tool.asynchronous(name, description, parameters, fn)`, where `fn` returns the language's awaitable,
exactly as `ToolHandler.asynchronous` does today. A blocking `run` with an asynchronous tool fails with Rust's
`async_handler_in_sync_call`, as today.

### 3.4 Streaming

```python
with agent.stream("Explain event loops") as stream:
    for event in stream:
        print(event.event_type)
    print(stream.result().content)
```

The other five iterate the same `AgentStream` per the existing "Stream iteration" row (`for...of`, `Iter()`, `foreach`,
`Iterable`, `Iterator`).

### 3.5 Per-run overrides and multi-turn

The optional second argument is the existing `AgentRunRequest`. Anything it sets overrides the stored definition for that run
only (Rust's `agent.request.layer` rules: a present member wins, arrays and objects replace whole):

```python
first = agent.run("Plan a trip to Oslo.")
second = agent.run("Make it two days shorter.", AgentRunRequest(history=first.history, max_turns=4))
```

The agent itself stays stateless between runs (see [Q4](#q4-does-an-agent-remember-the-conversation)); durable conversations
use the existing `session_id` with a persistence handle.

### 3.6 Model configuration

No new model API. `model` takes the existing `ModelConfig`, and `ModelConfig.from_name("gpt-4o-mini")` already exists in all six
SDKs (the schema's `string_shorthand`); Rust resolves the provider from the name and `base_url` (`model.provider.resolve`). A
full configuration is the same type with more members:

```python
model = ModelConfig(provider=ProviderKind.OPENAI_RESPONSES, name="gpt-5", base_url=endpoint, api_key=key,
                    timeout=180.0, retry_attempts=0, max_output_tokens=8192)
```

A host-served model (a scripted test model, a local function) stays a handler: `AgentOptions.model_handler` (see 4.3).

### 3.7 Blackboard / context and skills

```python
context = ContextStore.create(client, ContextCreateRequest())
skills = SkillCatalog.create(client, SkillsCreateRequest())
skills.add_search_path(SkillsAddSearchPathRequest(path="./skills"))

agent = Agent(client, AgentOptions(name="assistant", model=model, context=context, skills=skills))
# or let Rust build the catalog from directories:
agent = Agent(client, AgentOptions(name="assistant", model=model, context=context, skill_paths=["./skills"]))
```

`context` and `skills` are typed as the facade (`ContextStore`, `SkillCatalog`) in every SDK; on the wire they are still
`context_handle` and `skill_catalog_handle`. The agent borrows them: closing the agent does not close the store or the catalog
(the existing "borrowed handle" rule of facades). `skill_paths` is new in Rust: the agent owns that catalog and closes it with
itself.

### 3.8 The low-level call stays underneath

`Agent.run(prompt, request, cancellation)` is, by construction, the same Rust call as

```python
client.agent_run(AgentRunRequest(agent_handle=agent.handle, user_prompt=prompt, ...request members...),
                 AgentHandlers(tools=[...the Tool values as HostTool...]), cancellation)
```

Every member of `AgentRunRequest` and `AgentHandlers` remains reachable, either through `AgentOptions` (definition) or the
per-run `AgentRunRequest` (override), and `client.agent_run` / `client.agent_stream` remain public for callers that want no
stored definition at all (one-shot runs, generated harnesses, conformance cases).

## 4. What the Rust core adds

All of it lives in `crates/ish-core` and its published schemas; the generator only reads it.

### 4.1 Operations and handle kind

| Addition | Shape | Notes |
|---|---|---|
| handle kind `agent` | closes through `handle.close` like every facade kind | owns any `skill_paths` catalog it created |
| `agent.create` | `AgentOptions` → `AgentCreateResponse { handle }` | Validates the definition once (today's `agent.options.validate` and the `agent.request.compose` checks that do not need a prompt): unknown provider, duplicate tool names, missing tool descriptions, bad parameter schemas, a closed `context`/`skills` handle. A bad agent fails at construction, not at the first run. |
| `agent.options` | `{ handle }` → `AgentOptions` | Returns the stored, normalised definition (expanded tool schemas, resolved provider), so a user can read what Rust will send. |
| `AgentRunRequest.agent_handle` | new optional member | `agent.run` and `agent.stream.open` layer `[stored definition, request]` with the existing `agent.request.layer` rules before anything else; without `agent_handle` nothing changes. |
| `AgentOptions.skill_paths` | `list<string>` | Rust creates a catalog, adds the paths, sets `skill_catalog_handle`. |
| `ToolDescriptor.parameters` shorthand | see 5.2 | normalised wherever a descriptor enters Rust (`agent.create`, `agent.run`, `tool.from_descriptors`) |
| schema annotation `x-ish-handle` | on `context_handle`, `skill_catalog_handle`, `persistence_handle`, … | names the handle kind a string member carries, so the generator can type it as the facade (4.3) |

`AgentOptions` is the Rust struct of `AgentRunRequest` minus the per-run members (`user_prompt`, `history`, `approved_actions`,
`resume_checkpoint`, `checkpoint_run_id`, `stream_handle`, `trace_id`, `trace_context`), with two renames that remove today's
aliases: `agent_name` is `name` and `system_prompt`/`instructions` is `instructions` only. It is one serde struct flattened into
`AgentRunRequest` on the Rust side, so the two field lists cannot drift; a unit test in `ish-core` pins the split.

### 4.2 Host handlers that belong to the agent

Tool handlers are host functions and cannot live in Rust. The agent keeps them in the host, as `DurableWorkflow` already keeps
the step callbacks of its graph: `agent.create` receives the descriptors (and Rust records the callback names it expects, as
`registered_tools`), and every `run`/`stream` sends the retained handlers through the existing completion ABI. Rust refuses a run
whose handlers do not match the names recorded at create, with the existing `no callback registered for tool '<name>'` error.

### 4.3 Which `AgentHandlers` fields `AgentOptions` carries

| `AgentHandlers` field | In `AgentOptions` as | Why |
|---|---|---|
| `tools` | `tools: list<Tool>` | the common case |
| `workflows`, `host_subagents` | `workflows: list<Tool>`, `subagents: list<Subagent>` (`Subagent` built like `Tool`) | same shape, different entity type |
| `model` | `model_handler` | a host model (tests, local models) |
| `stream`, `lifecycle`, `policy_decision`, `tool_stages`, `host_persistence`, `draft_model` | not in `AgentOptions` | advanced: set them on `AgentHandlers` and call `client.agent_run` |

Which fields appear is declared once in `describe/runtime.json` (`agent_handlers[].in_options`), not chosen per language.

## 5. Tools

### 5.1 The options

| Option | How | Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|---|---|
| A. Derive the schema from the function | reflection or a macro, facts sent to `tool.schema_from_signature` | `inspect` + annotations | impossible at runtime (types are erased); needs a compiler plugin or a build step | impossible (no parameter names at runtime); needs `go generate` | reflection on the delegate's `MethodInfo`; lambdas have names but no docs | names only with `-parameters`; lambdas lose them | proc macro `#[ish::tool]` |
| B. Explicit schema with a Rust-decided shorthand | `{"city": "string", "days": "integer?"}` or full JSON Schema, expanded by Rust | same in all six | | | | | |
| C. A typed builder | `Params().string("city").integer("days", optional=True)` generated per language | same in all six, more symbols | | | | | |

Option A cannot be identical. Two of the six SDKs cannot do it at runtime at all, and the four that can would derive different
schemas from the same tool (Python reads `int | None` and defaults, C# nullable annotations, Java nothing for lambdas, Rust
whatever the macro sees). That is a behaviour difference, which the host-ergonomics table explicitly does not allow, and it
would also bring back per-language decision code that the generator gates forbid (`check_template_decisions.py`).

Option C is identical but adds a builder type and a dozen methods to every SDK for something JSON already expresses.

### 5.2 Recommendation: B, no new host-ergonomics row

`Tool.blocking(name, description, parameters, fn)` and `Tool.asynchronous(...)`, where `parameters` is plain JSON that Rust
normalises:

- If the object has `"type": "object"` at its top level, it is JSON Schema and is kept unchanged (today's behaviour).
- Otherwise each member is one parameter. Its value is either a type name (`"string"`, `"integer"`, `"number"`, `"boolean"`,
  `"array"`, `"object"`), required unless suffixed with `?`, or a JSON Schema fragment for that one parameter (for a description,
  an enum, a default):

  ```python
  {"city": "string", "days": "integer?", "unit": {"type": "string", "enum": ["C", "F"], "description": "Temperature unit"}}
  ```

- Rust writes `{"type": "object", "properties": ..., "required": [...]}` in declaration order, refuses an unknown type name with
  a catalogue error, and `agent.options` returns the expanded schema.

The rule lives in Rust (reusing the parameter-to-schema code behind `tool.schema_from_signature`), so the six SDKs send the same
bytes and get the same schema. The benchmark adapters' "string parameters, all required" schemas become `{p: "string" for p in
params}` with no `inspect` beyond reading the names they already read.

No new host-ergonomics row is needed: the shorthand is JSON, and `Tool.blocking`/`Tool.asynchronous` follow the existing
"Async model" row.

The handler takes `(arguments, cancellation)`. Today's `ToolHandler` takes `(name, arguments, cancellation)`; the name is
redundant for a handler bound to one tool. `Tool.blocking` wraps the function into a `ToolHandler` mechanically (drop the
first argument), which is generated glue with no decision in it. Python's `@tool` decorator and a Rust `#[tool]` macro are
deliberately not proposed; see [Q3](#q3-allow-signature-derived-tools-in-python-and-rust).

## 6. Generator changes

Each change is one rule in the language-neutral spec, carried by `describe/build.py` into `api.json`, implemented once in each
emitter (`emit/<lang>_classes.py` and the facade emitters), and covered by generated tests (`emit/facade_tests.py`) that every
SDK runs. No SDK gets a hand-written line; `glue.json` stays empty.

| Rule (in `sdks/c/abi/facades.json`) | What the emitters write | Precedent |
|---|---|---|
| `retained_handlers`: the constructor takes handler-carrying members of the creator request (`tools`, `workflows`, `subagents`, `model_handler`), keeps them, and every method with `handlers` sends them | a private field holding the handlers; methods pass it to the same `call_with_handlers` path `client.agent_run` uses | `DurableWorkflow` `graph` keeps its registered callbacks |
| `prompt_methods`: `{ "run": { "op": "agent.run", "prompt_field": "user_prompt", "stream": false }, "stream": {..., "stream": true} }` → method `(prompt: string, request?: AgentRunRequest, cancellation?)`; the facade sends `[request, {user_prompt, agent_handle}]` to `agent.request.layer` | the same method shape the facade methods have, with a string first parameter | facade `fixed` members and the `agent.request.layer` rule ("an SDK sends [request, {literal members}] and never merges objects itself") |
| `x-ish-handle` members: a request member annotated with a handle kind is typed as that kind's facade in an options type and serialised as its handle | one type mapping in each `*_classes.py` | `constructor_handle_fields` already maps `persistence_handle` → `persistence` for `ContextStore` |
| `Tool` / `Subagent` value types from `describe/runtime.json` (`agent_handlers[].value_type`): `blocking(name, description, parameters, fn)` and `asynchronous(...)` | a struct with the descriptor members and a `ToolHandler`, and two constructors | `ToolHandler.blocking` / `asynchronous`; `HostTool` |

Other changes:

- **`AgentOptions` name**: the name comes from the Rust schema title, as `AGUIEventOptions` and `DecisionsClientOptions` already
  do (both facades are constructed as `X(client, XOptions)` in all six SDKs today).
- **Go `Ptr[T]`**: one generated generic in the Go runtime template.
- **API locks**: all six move together (`api_lock.py --update`, additive); `check_sdk_signature_parity.py` compares them.
- **Conformance** (`sdks/conformance/cases.json`), one case per behaviour, in all six SDKs:
  `agent_create_validates_definition`, `agent_run_layers_definition_and_override`, `agent_stream_uses_definition`,
  `agent_tool_parameter_shorthand_expands`, `agent_tool_parameter_shorthand_refuses_unknown_type`,
  `agent_borrows_context_and_skills`, `agent_skill_paths_owned_and_closed`, `agent_closed_refuses_run`,
  `agent_run_equals_client_agent_run` (the same request bytes on the wire). Each error code gets an assertion; the operation
  trace and mutation checks apply as for every new operation.
- **READMEs**: each SDK README's quick start becomes the `Agent` form; `check_readme_quickstarts.py` keeps them compiling.

## 7. Naming

Shortest names that read well in all six languages and do not collide with common imports:

| Concept | Name | Status |
|---|---|---|
| client | `IshClient` | **stays**. `Client` alone collides in C#, Java, TypeScript and Rust (`HttpClient`, `reqwest::Client`, …); the explicit client is an owner rule. |
| agent | `Agent` | new facade |
| agent definition | `AgentOptions` | new type (follows `AGUIEventOptions`) |
| tool | `Tool` with `Tool.blocking` / `Tool.asynchronous` | new type |
| host subagent | `Subagent` with `Subagent.blocking` / `Subagent.asynchronous` | new type over `HostSubagent` |
| run result | `AgentRunResponse` | stays (optionally renamed `RunResult`, see Q6) |
| per-run override | `AgentRunRequest` | stays |
| stream | `AgentStream` | stays |
| definition members | `name`, `model`, `instructions`, `tools`, `context`, `skills`, `skill_paths`, `max_turns`, … | new in `AgentOptions` only; `AgentRunRequest` keeps `agent_name`, `system_prompt`, `instructions` unchanged |
| `HostTool`, `ToolDescriptor`, `AgentHandlers`, `ToolHandler` | | **stay public** as the low-level layer; documented under "Advanced: the request API" instead of the quick start |

Nothing is renamed or removed, so the release is additive.

## 8. Migration and versioning

| Repository | Impact | Size today |
|---|---|---|
| `ish-examples` | Each example's agent setup becomes `Agent(client, AgentOptions(...))` with `Tool.blocking`; the six languages keep producing identical output. Examples that show the request API (advanced) stay. | 61 of 65 source files at `origin/main` use the request API |
| `ish-harness.github.io` | Quick starts, the agents guide and tools guide switch to `Agent`; a new "Request API" page keeps the current material; API reference regenerates. | 36 docs pages mention it |
| `ish-code` | Optional: its agent loop may keep `client.agent_run` (it builds requests programmatically); only its docs examples need the new form. | 3 files |
| `ish-benchmarks` | Adapters go back to about the 0.1.0 length: `Agent(...)`, `Tool.blocking(fn.__name__, doc, {p: "string" for p in params}, ...)`, `context=ContextStore.create(...)`. The tool schemas are byte-identical to what the 0.1.8 adapters send, so parity is unaffected; the change happens only after the 0.1.8 runs finish. | 18 files in the 0.1.8 port |

Versioning: **0.2.0**. Nothing breaks (every 0.1.8 symbol stays), so 0.1.9 would be enough under semver, but the primary API of
every SDK, every README and every docs page changes, and 0.2.0 tells users to look again. The release gate is unchanged:
`verify_siblings.py` with `ish-examples`, the docs site and `ish-code` synced to 0.2.0 must print `RESULT: PASS`.

## 9. Open questions for the owner

### Q1. Options object or flattened keyword arguments in Python?

`Agent(client, AgentOptions(name=..., model=...))` is identical in shape to the other five and needs no new rule.
`Agent(client, name=..., model=...)` is shorter but only Python can do it (TypeScript's object literal is already close to it;
Go, C#, Java and Rust cannot), so it needs the "Construction syntax" row amended: "a facade whose constructor takes an options type
takes its members as keyword arguments".
**Recommendation:** keep the options object in all six; it costs one word and keeps one shape everywhere.

### Q2. Should `IshClient` become optional (a process-wide default client)?

`Agent(AgentOptions(...))` without a client would match 0.1.0, but it means hidden global state in six languages, a default
`close` story, and a second constructor on every facade.
**Recommendation:** keep the explicit client (current owner rule). Make `ClientOptions` an optional parameter of `IshClient.open`
(`IshClient.open()`; Go keeps `ClientOptions{}` as a value type), which the "Optional and default parameters" row already covers.

### Q3. Allow signature-derived tools in Python and Rust?

A Python `@tool` decorator (and a Rust `#[ish::tool]` macro) that send the signature to `tool.schema_from_signature` would be the
closest thing to 0.1.0, but only two of six SDKs could have it, and the derived schema depends on the language's type system. That
is a feature difference, not an ergonomic one.
**Recommendation:** no. Ship only the shorthand (5.2). Revisit only if the owner accepts a "Tool schema from a function" row with
TypeScript, Go, C# and Java marked "not available".

### Q4. Does an agent remember the conversation?

Option (a): stateless; multi-turn passes `history` (or `session_id` with persistence) per run, as in 3.5. Option (b): the agent
keeps the last history in Rust and `run` continues it, with `agent.reset()`.
**Recommendation:** (a). It keeps `run` repeatable and concurrent runs on one agent safe; a conversation object can be added
later as its own handle kind (`agent.session`) without changing `run`.

### Q5. Tool function signature: `(arguments, cancellation)` or `(arguments)`?

Dropping cancellation makes the simplest tool one parameter shorter in Python, C# and Java (TypeScript already allows ignoring
it, and Go and Rust idioms pass it anyway), but a long-running tool could then never observe cancellation.
**Recommendation:** `(arguments, cancellation)` in all six. The same signature everywhere matters more than one ignored parameter.

### Q6. Rename `AgentRunResponse` to a shorter result name?

`result = agent.run(...)` reads fine with the current type, and a rename would be the only breaking change in the release.
**Recommendation:** keep `AgentRunResponse`; there is no rename in 0.2.0.

### Q7. Keep the shorthand detection rule as proposed?

"Top-level `"type": "object"` means JSON Schema" is ambiguous for a tool whose only parameter is named `type` with type object; that
tool must use full JSON Schema. The alternative is a separate member (`ToolDescriptor.params` beside `parameters`), which is
unambiguous but adds a second field to every descriptor.
**Recommendation:** keep the single `parameters` member with the detection rule; Rust documents the edge case.

### Q8. Version number

**Recommendation:** 0.2.0 (section 8), with the request API documented as stable and unchanged.

## 10. Implementation order (after approval)

1. Rust: `AgentOptions` split, `agent.create`, `agent.options`, `agent_handle` layering, parameter shorthand, `skill_paths`,
   `x-ish-handle` annotations; unit tests in `ish-core`.
2. Spec: the `Agent` facade and its four rules in `facades.json`, `Tool`/`Subagent` in `describe/runtime.json`; the facade spec
   gate (`sdks/c/scripts/check_facades.py`) learns the new rules.
3. Emitters: the four features in all six languages in one change, with generated facade tests.
4. Conformance cases, API locks, READMEs and the `sdks/README.md` agent sections.
5. Siblings: `ish-examples`, the docs site, `ish-code`, then `ish-benchmarks` adapters after the 0.1.8 benchmark runs.
